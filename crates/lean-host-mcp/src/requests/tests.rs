use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Map, Value, json};

use super::{
    RequestError, RequestSettings, StoreError, canonical_json, check_id, error_result, id_from, intent, server_id,
    stamp_error, stamp_result,
};
use crate::config_file::RequestsFileConfig;
use crate::server::carry;
use crate::tools::ResponseCarrier;

const ID: &str = "req-00001";

fn object(value: Value) -> anyhow::Result<Map<String, Value>> {
    if let Value::Object(map) = value {
        Ok(map)
    } else {
        anyhow::bail!("not an object: {value}")
    }
}

/// The JSON object in the first text item of `result`.
fn first_text(result: &CallToolResult) -> anyhow::Result<Value> {
    let text = result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .ok_or_else(|| anyhow::anyhow!("no text item"))?;
    Ok(serde_json::from_str(&text.text)?)
}

#[test]
fn ids_follow_the_rule_and_srv_ids_belong_to_the_server() -> anyhow::Result<()> {
    let longest = "x".repeat(128);
    for good in ["abcdefgh", "a.b_c:d-e", longest.as_str()] {
        check_id(good).map_err(|error| anyhow::anyhow!("{good}: {}", error.message))?;
    }
    let too_long = "x".repeat(129);
    for bad in [
        "short",
        too_long.as_str(),
        "has space1",
        "caf\u{e9}-1234",
        "srv-12345678",
    ] {
        assert_eq!(
            check_id(bad).map_err(|error| error.code),
            Err("invalid_request_id"),
            "{bad}"
        );
    }
    assert!(server_id().starts_with("srv-"));
    assert_eq!(
        id_from(&json!(12_345_678)).map_err(|error| error.code),
        Err("invalid_request_id")
    );
    assert_eq!(id_from(&json!(ID)).map_err(|error| error.code), Ok(ID.to_owned()));
    Ok(())
}

#[test]
fn intent_sorts_keys_at_every_level() -> anyhow::Result<()> {
    let one = object(json!({"b": "\u{e9}\n", "a": {"y": [2, {"q": null, "p": true}], "x": 1}}))?;
    let other = object(json!({"a": {"x": 1, "y": [2, {"p": true, "q": null}]}, "b": "\u{e9}\n"}))?;
    let mut text = String::new();
    canonical_json(&json!({"tool": "lean_build", "arguments": one}), &mut text);
    assert_eq!(
        text,
        "{\"arguments\":{\"a\":{\"x\":1,\"y\":[2,{\"p\":true,\"q\":null}]},\"b\":\"\u{e9}\\n\"},\"tool\":\"lean_build\"}"
    );
    // SHA-256 of that text, from `shasum -a 256`.
    let digest = "e1bfa52dccc8796ce072600de2f452cf8fb7e42ac01e53f6d5c2b52768b2aacd";
    assert_eq!(intent("lean_build", &one), digest);
    assert_eq!(intent("lean_build", &other), digest);
    assert_ne!(intent("lean_verify", &one), digest);
    // Array order is part of the call.
    let swapped = object(json!({"b": "\u{e9}\n", "a": {"y": [{"q": null, "p": true}, 2], "x": 1}}))?;
    assert_ne!(intent("lean_build", &swapped), digest);
    Ok(())
}

#[test]
fn every_reply_carries_its_id_at_the_top() -> anyhow::Result<()> {
    for carrier in [
        ResponseCarrier::Text,
        ResponseCarrier::Both,
        ResponseCarrier::Structured,
    ] {
        let mut result = carry(&json!({"ok": true}), carrier);
        stamp_result(&mut result, ID);
        if let Some(structured) = &result.structured_content {
            assert_eq!(structured.get("request_id"), Some(&json!(ID)), "{carrier:?}");
        }
        if !result.content.is_empty() {
            assert_eq!(first_text(&result)?.get("request_id"), Some(&json!(ID)), "{carrier:?}");
        }
    }

    // rmcp reports undecodable arguments as plain text.
    let mut result = CallToolResult::error(vec![ContentBlock::text(
        "failed to deserialize parameters: missing field `files`",
    )]);
    stamp_result(&mut result, ID);
    let body = first_text(&result)?;
    assert_eq!(body.pointer("/error/code"), Some(&json!("invalid_arguments")));
    assert_eq!(body.get("request_id"), Some(&json!(ID)));

    // Plain text that is not an error stays as it is.
    let mut result = CallToolResult::success(vec![ContentBlock::text("plain")]);
    stamp_result(&mut result, ID);
    assert_eq!(
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.as_str()),
        Some("plain")
    );

    let mut error = McpError::invalid_params("tool not found", None);
    stamp_error(&mut error, ID);
    assert_eq!(error.data, Some(json!({"request_id": ID})));
    let mut error = McpError::internal_error("busy", Some(json!({"reason": "r"})));
    stamp_error(&mut error, ID);
    assert_eq!(error.data, Some(json!({"reason": "r", "request_id": ID})));
    let mut error = McpError::internal_error("busy", Some(json!("text")));
    stamp_error(&mut error, ID);
    assert_eq!(error.data, Some(json!({"detail": "text", "request_id": ID})));
    Ok(())
}

#[test]
fn a_refusal_is_a_tool_error_the_client_can_read() -> anyhow::Result<()> {
    let reply = RequestError::store(&StoreError::Task("gone".to_owned())).reply(ID, ResponseCarrier::Text);
    assert_eq!(reply.is_error, Some(true));
    let body = first_text(&reply)?;
    assert_eq!(body.pointer("/error/code"), Some(&json!("request_store_failed")));
    assert_eq!(body.pointer("/error/retryable"), Some(&json!(true)));
    assert_eq!(body.pointer("/error/retry_after_millis"), Some(&json!(1000)));
    assert_eq!(body.get("request_id"), Some(&json!(ID)));

    let reply = RequestError::unavailable().reply(ID, ResponseCarrier::Structured);
    let body = reply
        .structured_content
        .ok_or_else(|| anyhow::anyhow!("no structured content"))?;
    assert_eq!(body.pointer("/error/code"), Some(&json!("requests_unavailable")));
    assert_eq!(body.pointer("/error/retryable"), None);
    Ok(())
}

#[test]
fn protocol_errors_keep_their_data_and_gain_a_code() -> anyhow::Result<()> {
    let result = error_result(&McpError::invalid_params("bad", None), ResponseCarrier::Text);
    assert_eq!(result.is_error, Some(true));
    let body = first_text(&result)?;
    assert_eq!(body.pointer("/error/code"), Some(&json!("invalid_arguments")));
    assert_eq!(body.pointer("/error/message"), Some(&json!("bad")));

    let busy = McpError::internal_error(
        "no turn",
        Some(json!({"reason": "project_admission_timeout", "retryable": true, "blocked_by": null})),
    );
    let body = first_text(&error_result(&busy, ResponseCarrier::Text))?;
    assert_eq!(body.pointer("/error/code"), Some(&json!("project_admission_timeout")));
    assert_eq!(body.pointer("/error/retryable"), Some(&json!(true)));
    assert_eq!(body.pointer("/error/blocked_by"), None);
    Ok(())
}

#[test]
fn settings_keep_defaults_and_refuse_zero() {
    assert_eq!(
        RequestSettings::from_file(&RequestsFileConfig::default()),
        Ok(RequestSettings::default())
    );
    let set = |retention_hours, max_rows, wait_max_secs| {
        RequestSettings::from_file(&RequestsFileConfig {
            retention_hours,
            max_rows,
            wait_max_secs,
            check_wait_secs: None,
        })
    };
    assert!(set(Some(0), None, None).is_err());
    assert!(set(None, Some(0), None).is_err());
    assert!(set(None, None, Some(0)).is_err());
    let custom = set(Some(1), Some(5), Some(7));
    assert_eq!(custom.map(|settings| settings.max_rows), Ok(5));
    for secs in [0, 86_401] {
        let file = RequestsFileConfig {
            check_wait_secs: Some(secs),
            ..RequestsFileConfig::default()
        };
        assert_eq!(
            RequestSettings::from_file(&file),
            Err("[requests] check_wait_secs must be from 1 to 86400".to_owned())
        );
    }
}

fn check_project() -> anyhow::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    std::fs::write(root.join("lakefile.lean"), "package status\n")?;
    std::fs::write(root.join("lean-toolchain"), "leanprover/lean4:v4.37.0\n")?;
    std::fs::write(root.join("lake-manifest.json"), "{}\n")?;
    Ok(dir)
}

fn open_runner(
    dir: &tempfile::TempDir,
    settings: RequestSettings,
    runtime: crate::ProjectRuntimeConfig,
) -> anyhow::Result<std::sync::Arc<super::RequestRunner>> {
    use crate::broker::{BrokerConfig, ProjectBroker};
    use crate::tools::{ToolConfig, ToolContext};

    let root = dir.path().canonicalize()?;
    let ctx = ToolContext {
        broker: ProjectBroker::new_with_runtime_config(BrokerConfig::serving(root.clone()), runtime),
        config: ToolConfig::default(),
    };
    Ok(super::RequestRunner::open(ctx, &root, settings)?)
}

fn check_runner(
    settings: RequestSettings,
) -> anyhow::Result<(tempfile::TempDir, std::sync::Arc<super::RequestRunner>)> {
    let dir = check_project()?;
    let runner = open_runner(&dir, settings, crate::ProjectRuntimeConfig::default())?;
    Ok((dir, runner))
}

async fn hold_build(runner: &super::RequestRunner) -> anyhow::Result<crate::project_lock::WriteTurn> {
    crate::project_lock::ensure_write(
        &runner.ctx.broker.project_lock(&runner.store_dir),
        "build-0001",
        tokio::time::Instant::now()
            .checked_add(std::time::Duration::from_secs(5))
            .ok_or_else(|| anyhow::anyhow!("build deadline out of range"))?,
        &crate::cancellation::CallCancellation::current(),
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))
}

#[tokio::test]
async fn named_check_keeps_its_turn_and_gets_its_full_runtime_after_a_build() -> anyhow::Result<()> {
    use std::time::Duration;

    let file = toml::from_str::<RequestsFileConfig>("check_wait_secs = 3600")?;
    let settings = RequestSettings::from_file(&file).map_err(anyhow::Error::msg)?;
    let (_dir, runner) = check_runner(settings)?;
    let runtime = runner.ctx.broker.request_timeout_millis();
    let write = hold_build(&runner).await?;
    let args = object(json!({"kind":"project", "include": ["toolchain"]}))?;
    let row = runner
        .run(ID, "lean_status", args.clone(), None)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    assert_eq!(row.deadline_at - row.created_at, 3_600_000);
    // Move Tokio's timer past the usual admission deadline without a slow build.
    tokio::time::pause();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(runtime + 1)).await;
    tokio::time::resume();
    let queued = runner
        .run(ID, "lean_status", args, None)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    assert_eq!((queued.state, queued.started_at), (super::State::Queued, None));
    drop(write);
    let done = runner
        .wait(ID, Some(Duration::from_secs(5)))
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    assert_eq!(done.state, super::State::Done);
    let reply = runner.stored_reply(&done);
    assert_ne!(reply.is_error, Some(true), "{:?}", first_text(&reply)?);
    assert_eq!(done.started_at, Some(done.deadline_at - i64::try_from(runtime)?));
    Ok(())
}

#[tokio::test]
async fn expired_check_wait_never_starts_even_after_the_build_ends() -> anyhow::Result<()> {
    use std::time::Duration;

    let (_dir, runner) = check_runner(RequestSettings {
        check_wait: Some(Duration::from_millis(50)),
        ..RequestSettings::default()
    })?;
    let write = hold_build(&runner).await?;
    let args = object(json!({"files": ["Probe.lean"]}))?;
    let run = || runner.run(ID, "lean_imports", args.clone(), None);
    let queued = run().await.map_err(|e| anyhow::anyhow!(e.message))?;
    let end = runner
        .wait(ID, Some(Duration::from_secs(5)))
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    drop(write);
    let again = run().await.map_err(|e| anyhow::anyhow!(e.message))?;
    assert_eq!((end.state, end.started_at), (super::State::TimedOut, None));
    assert_eq!(again.deadline_at, queued.deadline_at);
    assert_eq!(again.state, end.state);
    assert_eq!(
        first_text(&runner.stored_reply(&again))?
            .pointer("/error/reason")
            .and_then(Value::as_str),
        Some("project_admission_timeout")
    );
    Ok(())
}

#[tokio::test]
async fn default_check_keeps_its_submission_deadline() -> anyhow::Result<()> {
    let (_dir, runner) = check_runner(RequestSettings::default())?;
    let runtime = i64::try_from(runner.ctx.broker.request_timeout_millis())?;
    let queued = runner
        .run(ID, "lean_status", object(json!({"kind":"project"}))?, None)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    let done = runner
        .wait(ID, Some(std::time::Duration::from_secs(5)))
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    assert_eq!(done.state, super::State::Done);
    assert_eq!(queued.deadline_at, queued.created_at + runtime);
    assert_eq!(done.deadline_at, queued.deadline_at);
    Ok(())
}

#[tokio::test]
async fn recovery_keeps_the_submitted_wait_and_runtime_across_config_changes() -> anyhow::Result<()> {
    use std::time::Duration;

    let separate = RequestSettings {
        check_wait: Some(Duration::from_secs(3600)),
        ..RequestSettings::default()
    };
    let shared = RequestSettings::default();
    for (before, after) in [(separate, shared), (shared, separate), (separate, separate)] {
        let (dir, runner) = check_runner(before)?;
        let runtime = i64::try_from(runner.ctx.broker.request_timeout_millis())?;
        let build = hold_build(&runner).await?;
        let queued = runner
            .run(
                ID,
                "lean_status",
                object(json!({"kind":"project","include":["toolchain"]}))?,
                None,
            )
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        runner.shutdown().await;
        drop(build);
        drop(runner);

        let changed = crate::ProjectRuntimeConfig::from_env_with_file(
            &crate::config_file::RuntimeFileConfig {
                request_timeout_millis: Some(30_000),
                ..Default::default()
            },
            1,
        )?;
        let runner = open_runner(&dir, after, changed)?;
        let build = hold_build(&runner).await?;
        runner.recover().await?;
        assert_eq!(runner.store().get(ID.to_owned()).await?, Some(queued.clone()));
        drop(build);
        let done = runner
            .wait(ID, Some(Duration::from_secs(5)))
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        assert_eq!(done.state, super::State::Done);
        assert_ne!(runner.stored_reply(&done).is_error, Some(true));
        let start = done.started_at.ok_or_else(|| anyhow::anyhow!("check never started"))?;
        let expected = if before.check_wait.is_some() {
            start + runtime
        } else {
            queued.deadline_at
        };
        assert_eq!(done.deadline_at, expected, "{before:?} -> {after:?}");
    }
    Ok(())
}

#[tokio::test]
async fn recovery_keeps_the_submission_deadline_of_a_version_one_check() -> anyhow::Result<()> {
    use std::time::Duration;

    let dir = check_project()?;
    let root = dir.path().canonicalize()?;
    let conn = rusqlite::Connection::open(root.join(super::store::DATABASE_NAME))?;
    conn.execute_batch(super::store::SCHEMA_V1)?;
    conn.pragma_update(None, "user_version", 1)?;
    let now = super::now_millis();
    let deadline = now + 60_000;
    let args = object(json!({"kind":"project","include":["toolchain"]}))?;
    conn.execute(
        "INSERT INTO requests(id, tool, intent, arguments, root, kind, state, created_at, deadline_at)
         VALUES (?1, 'lean_status', ?2, ?3, ?4, 'check', 'queued', ?5, ?6)",
        rusqlite::params![
            ID,
            intent("lean_status", &args),
            serde_json::to_string(&args)?,
            root.to_string_lossy(),
            now,
            deadline
        ],
    )?;
    drop(conn);
    let settings = RequestSettings {
        check_wait: Some(Duration::from_secs(3600)),
        ..RequestSettings::default()
    };
    let runner = open_runner(&dir, settings, crate::ProjectRuntimeConfig::default())?;
    runner.recover().await?;
    let done = runner
        .wait(ID, Some(Duration::from_secs(5)))
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    assert_eq!(done.state, super::State::Done);
    assert_ne!(runner.stored_reply(&done).is_error, Some(true));
    assert_eq!(done.deadline_at, deadline);
    Ok(())
}
