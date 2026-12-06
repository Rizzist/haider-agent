#![allow(clippy::expect_used)]
//! Regression from the independent prompt-cache review: a partial trim must
//! avoid compaction at entry and after a native read, including after restart.
//! Uses the real CLI, production daemon runtime, UDS and a loopback provider.
mod support;
use haider_accounts::{MemoryVault, Vault};
use haider_daemon::{
    DaemonConfig, DaemonDependencies, ProviderFactory, ProviderFactoryConfig, ResolvedTurnProvider,
};
use haider_protocol::{error::HaiderError, ids::CredentialAlias, session::SessionMetadataV1};
use haider_provider::{AnthropicProvider, Provider, prompt_cache_fake as fake};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
struct Factory {
    provider: Arc<dyn Provider>,
    window: Arc<AtomicU64>,
}
#[async_trait::async_trait]
impl ProviderFactory for Factory {
    async fn resolve_for_turn(
        &self,
        m: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        Ok(ResolvedTurnProvider {
            model_catalog_key: None,
            provider: self.provider.clone(),
            provider_name: m.provider.clone(),
            model: m.model.clone(),
            context_window: Some(self.window.load(Ordering::SeqCst)).filter(|n| *n > 0),
            account_alias: Some("astra-synthetic".into()),
            account_incarnation: None,
            quota_account: None,
            active_no_auth: false,
            initial_rotation: None,
            rotation_budget_consumed: false,
            attempt_resolver: None,
            compaction_promotion: None,
        })
    }
}
fn save(name: &str, value: &Value) {
    let Some(dir) = std::env::var_os("HAIDER_CACHE_EVIDENCE_DIR") else {
        return;
    };
    std::fs::create_dir_all(&dir).expect("directory");
    std::fs::write(
        Path::new(&dir).join(name),
        serde_json::to_vec_pretty(value).expect("json"),
    )
    .expect("save");
}
async fn cli(root: &Path, workspace: &Path, args: Vec<String>, label: &str) -> Value {
    let bin = Path::new(env!("CARGO_BIN_EXE_haiderd")).with_file_name(if cfg!(windows) {
        "haider.exe"
    } else {
        "haider"
    });
    assert!(
        bin.is_file(),
        "prebuild runtime siblings: cargo build -p haider-cli -p haider-daemond -p haider-tui-exe --bins"
    );
    let mut cmd = tokio::process::Command::new(bin);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HAIDER_PROFILE_DIR", root.join("store"))
        .env("HAIDER_RUNTIME_DIR", root.join("runtime"))
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        .env("HAIDER_NO_UPDATE_CHECK", "1")
        .env("HAIDER_TEST_DEVICE_NAME", "test-mac")
        .env("HOME", root.join("home"))
        .env("TERM", "dumb")
        .current_dir(workspace)
        .args(&args)
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(150), cmd.output())
        .await
        .expect("CLI timeout")
        .expect("CLI output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    save(
        &format!("{label}-cli.json"),
        &json!({"args":args,"rc":output.status.code(),"stdout":stdout,"stderr":stderr}),
    );
    let mut doc: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or(json!({"invalid_stdout":stdout.to_string()}));
    doc["_review_rc"] = json!(output.status.code());
    doc
}
fn max_used(value: &Value) -> u64 {
    match value {
        Value::Object(o) => o
            .get("used_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .max(o.values().map(max_used).max().unwrap_or(0)),
        Value::Array(a) => a.iter().map(max_used).max().unwrap_or(0),
        _ => 0,
    }
}
#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "Seeds only the fresh in-memory vault used by this loopback CLI fixture."
)]
async fn journey(
    label: &str,
    output_reservation: u64,
    restart: bool,
    pressure: Option<(usize, bool)>,
) {
    let model = "claude-opus-5";
    let turns = pressure.map_or(40, |(excess, _)| 14 + excess);
    let fast_output = output_reservation;
    let root = support::test_root("acli-");
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).expect("work");
    std::fs::create_dir_all(root.path().join("home")).expect("home");
    let files: Vec<_> = (0..16)
        .map(|i| {
            let file = work.join(format!("notes-{i:02}.txt"));
            std::fs::write(
                &file,
                format!(
                    "Astra synthetic architecture notes {i:02} preserve each completed file read.\n"
                )
                .repeat(45),
            )
            .expect("seed");
            file
        })
        .collect();
    let mut rounds = HashMap::<usize, usize>::new();
    let fake = fake::RecordingCacheHttp::start_responding(Box::new(move |_, body| {
        let texts: Vec<&str> = body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .filter_map(|block| block["text"].as_str())
            .collect();
        if texts
            .last()
            .is_some_and(|text| text.contains("Summarize the preceding conversation"))
        {
            return fake::FakeReply::Text(format!(
                "Summary {}. Preserve the completed work.",
                fake::hash(&fake::neutral(body)),
            ));
        }
        let turn = texts
            .iter()
            .rev()
            .find_map(|text| {
                let start = text.find("[[astra-turn=")? + "[[astra-turn=".len();
                let end = text[start..].find("]]")? + start;
                text[start..end].parse::<usize>().ok()
            })
            .expect("tagged turn");
        // Entry-pressure controls finish without adding another tool result;
        // growth-pressure controls add the native read before the second request.
        if pressure.is_some_and(|(excess, growing)| !growing && turn >= 12 + excess) {
            return fake::FakeReply::Text(format!("Turn {turn} complete."));
        }
        let round = rounds.entry(turn).or_default();
        if *round == 0 {
            *round += 1;
            return fake::FakeReply::ToolCalls(vec![json!({
                "id": format!("read-{turn}-{round}"),
                "name": "fs_read",
                "input": { "path": files[turn % files.len()] },
            })]);
        }
        fake::FakeReply::Text(format!("Turn {turn} complete."))
    }))
    .await;
    let vault = MemoryVault::new();
    let alias = CredentialAlias::new("astra-synthetic");
    vault
        .put(&alias, b"synthetic-only")
        .expect("synthetic fixture");
    let window = Arc::new(AtomicU64::new(0));
    let factory = Arc::new(Factory {
        provider: Arc::new(
            AnthropicProvider::new(vault.resolve(&alias).expect("handle"), model)
                .expect("provider")
                .with_account(alias)
                .with_api_url(&fake.url),
        ),
        window: window.clone(),
    });
    let dependencies = DaemonDependencies {
        provider_factory: ProviderFactoryConfig::Injected {
            factory,
            providers: BTreeSet::from(["anthropic".to_owned()]),
        },
        ..Default::default()
    }
    .with_tool_capability_profile(haider_core::ToolCapabilityProfile::HeadlessCoding);
    let profile = haider_client::resolve_profile(&haider_client::ProfileEnv {
        profile_dir: Some(root.path().join("store")),
        runtime_dir: Some(root.path().join("runtime")),
        home: Some(root.path().join("home")),
        ..Default::default()
    })
    .expect("profile");
    let config = DaemonConfig::new(profile.profile_id, profile.store_dir, profile.runtime_dir);
    let mut task = Some(support::ready_with_dependencies(&config, dependencies.clone()).await);
    let mut session: Option<String> = None;
    let mut marks = Vec::new();
    let mut used = 0_u64;
    let mut docs = Vec::new();
    let mut removed = BTreeSet::new();
    for turn in 0..turns {
        if let Some((excess, growing)) = pressure {
            if turn == 12 + excess {
                window.store(
                    output_reservation
                        + if growing {
                            used + 500
                        } else {
                            used.saturating_sub(400)
                        },
                    Ordering::SeqCst,
                );
            }
        } else if turn == 27 {
            assert!(used > 0);
            window.store(used * 100 / 65, Ordering::SeqCst);
        }
        if restart
            && pressure.map_or(turn == 28 || turn == 30 || turn == 34, |(excess, _)| {
                turn == 12 + excess || turn == 13 + excess
            })
        {
            let t = task.take().expect("daemon");
            t.shutdown_handle().request("review restart");
            t.join().await.expect("stop");
            task = Some(support::ready_with_dependencies(&config, dependencies.clone()).await);
            marks.push(
                json!({"event":"restart","request":fake.records.lock().expect("records").len()}),
            );
        }
        marks.push(json!({"event":format!("turn-{turn}"),"request":fake.records.lock().expect("records").len()}));
        let mut args = vec![
            "run".into(),
            "-p".into(),
            format!("[[astra-turn={turn}]] Read the fixture and continue."),
            "--json".into(),
            "--timeout".into(),
            "120s".into(),
        ];
        if let Some(id) = session.as_ref() {
            args.extend(["--session".into(), id.clone()]);
        } else {
            args.extend([
                "--provider".into(),
                "anthropic".into(),
                "--model".into(),
                model.into(),
            ]);
            args.extend([
                "--speed".into(),
                "fast".into(),
                "--max-output-tokens".into(),
                fast_output.to_string(),
            ]);
        }
        let doc = cli(root.path(), &work, args, &format!("{label}-{turn}")).await;
        save(
            &format!("{label}-requests.json"),
            &json!(fake.records.lock().expect("records").clone()),
        );
        if fast_output == 29000 && turn == 27 {
            assert_eq!(doc["_review_rc"], 70, "zero-excess baseline failure");
            assert_eq!(doc["error"]["code"], "store_corrupt");
            assert!(
                doc["error"]["message"]
                    .as_str()
                    .expect("message")
                    .contains("clean compaction boundary exceeds active projection")
            );
            docs.push(doc);
            break;
        }
        assert_eq!(doc["_review_rc"], 0, "{label} turn {turn}: {doc}");
        for event in doc["events"].as_array().expect("events") {
            let payload = &event["payload"];
            if payload["event"] == "completed" && payload["item"]["kind"] == "context_savings_v1" {
                let data = &payload["item"]["data"];
                assert_ne!(
                    data["tier"], "summarize",
                    "never compact when a safe trim fits"
                );
                if let Some(ids) = data["removed_tool_call_ids"].as_array() {
                    assert!(!ids.is_empty());
                    for id in ids {
                        assert!(
                            removed.insert(id.as_str().expect("removed ID").to_owned()),
                            "trim identities survive restart"
                        );
                    }
                }
            }
        }
        if let Some((excess, growing)) = pressure
            && turn == 12 + excess
        {
            let trims: Vec<_> = doc["events"]
                .as_array()
                .expect("events")
                .iter()
                .filter(|e| {
                    e["payload"]["event"] == "completed"
                        && e["payload"]["item"]["kind"] == "context_savings_v1"
                })
                .collect();
            assert_eq!(trims.len(), 1, "one history rewrite at pressure");
            assert_eq!(
                trims[0]["payload"]["item"]["data"]["removed_tool_call_ids"],
                json!(["read-0-1"]),
                "smallest safe trim"
            );
            let start = marks.last().expect("turn mark")["request"]
                .as_u64()
                .expect("ordinal") as usize;
            let records = fake.records.lock().expect("records");
            let first_has_oldest = records[start]["body"]["messages"]
                .as_array()
                .expect("messages")
                .iter()
                .flat_map(|m| m["content"].as_array().into_iter().flatten())
                .any(|b| b["id"] == "read-0-1");
            assert_eq!(
                first_has_oldest, growing,
                "trim at the intended request boundary"
            );
        }
        // Every primary wire request must continue to exclude previously removed pairs.
        for record in fake.records.lock().expect("records").iter().rev().take(1) {
            for m in record["body"]["messages"].as_array().expect("messages") {
                for block in m["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" {
                        assert_ne!(block["is_error"], true, "native file read succeeded");
                        assert_eq!(
                            block["content"]
                                .to_string()
                                .matches("Astra synthetic architecture notes")
                                .count(),
                            45,
                            "the complete file result is preserved"
                        );
                    }
                    if let Some(id) = block["id"]
                        .as_str()
                        .or_else(|| block["tool_use_id"].as_str())
                    {
                        assert!(
                            !removed.contains(id),
                            "removed pair {id} returned after trim/restart"
                        );
                    }
                }
            }
        }
        if session.is_none() {
            session = Some(doc["session_id"].as_str().expect("session").to_owned());
        }
        used = max_used(&doc);
        docs.push(doc);
        save(&format!("{label}-marks.json"), &json!(marks));
        save(&format!("{label}-events.json"), &json!(docs));
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let t = task.take().expect("daemon");
    t.shutdown_handle().request("review complete");
    t.join().await.expect("stop");
    let records = fake.records.lock().expect("records").clone();
    fake.task.abort();
    if fast_output != 29000 {
        assert_eq!(docs.len(), turns);
        assert!(!removed.is_empty());
    }
    save(&format!("{label}-requests.json"), &json!(records));
    save(&format!("{label}-marks.json"), &json!(marks));
    save(&format!("{label}-events.json"), &json!(docs));
    assert!(
        records
            .iter()
            .any(|r| r["usage"]["read"].as_u64().unwrap_or(0) > 0)
    );
    assert!(
        records
            .iter()
            .all(|r| r["body"].to_string().matches("\"cache_control\"").count() <= 4)
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_trim_at_turn_entry_27000() {
    journey("cli-boundary-27000", 27000, false, None).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_trim_after_tool_growth_28000() {
    journey("cli-boundary-28000", 28000, false, None).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_trim_at_turn_entry_after_restart_27000() {
    journey("cli-boundary-27000-restart", 27000, true, None).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_trim_after_tool_growth_after_restart_28000() {
    journey("cli-boundary-28000-restart", 28000, true, None).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_excess_matches_existing_compaction_failure_29000() {
    journey("cli-boundary-29000", 29000, false, None).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_trim_one_to_five_pairs_at_both_boundaries_through_restart() {
    for excess in 1..=5 {
        for growing in [false, true] {
            journey(
                &format!("cli-excess-{excess}-growth-{growing}"),
                27000,
                true,
                Some((excess, growing)),
            )
            .await;
        }
    }
}
