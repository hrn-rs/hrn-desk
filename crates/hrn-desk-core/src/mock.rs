//! Offline fleet for `--mock`: a director, two workspaces with a sub-director and sessions
//! each, one structured tab per priority bucket, and a replayable event script.

use serde_json::json;

use crate::client::ArtifactBody;
use crate::ops::{MuxOp, is_prunable};
use crate::protocol::{
    CreateTabRequest, MuxEvent, TabDto, TabEventEnvelope, TabRole, TabStatus, WorkspaceDto,
};
use crate::store::Store;

pub const NOW_MS: u64 = 1_765_400_000_000;

fn ws(id: &str, index: usize, name: &str, branch: &str) -> WorkspaceDto {
    WorkspaceDto {
        id: id.into(),
        index,
        name: name.into(),
        cwd: format!("C:/work/{name}"),
        git_branch: Some(branch.into()),
        created_at_ms: NOW_MS - 86_400_000,
        updated_at_ms: NOW_MS,
    }
}

fn tab(value: serde_json::Value) -> TabDto {
    serde_json::from_value(value).expect("mock tab is valid")
}

/// What a current daemon advertises on `/v1/health`.
pub fn capabilities() -> Vec<String> {
    [
        "file_diff",
        "tool_duration",
        "tool_status",
        "pty_jsonl_transcript",
        "artifacts",
        "tab_events_sse",
        "context_window",
        "prompt_queue",
    ]
    .map(str::to_owned)
    .to_vec()
}

pub fn workspaces() -> Vec<WorkspaceDto> {
    vec![
        ws("ws_core", 0, "kernel", "w5/desk"),
        ws("ws_web", 1, "atlas-web", "main"),
        ws("ws_ops", 2, "infra", "main"),
    ]
}

/// Long synthetic chat for stress-testing the transcript list.
fn long_history(entries: usize) -> serde_json::Value {
    let para = "Checked the task queue and the scheduler logs: the node waits on a resource past the \
        limit because the busy-slot counter is not decremented after a cancel. The fix touches two \
        places, tests are green, the full suite and a timing regression check are still to run.";
    let items: Vec<serde_json::Value> = (0..entries)
        .map(|i| {
            let (role, text) = match i % 3 {
                0 => ("user", format!("Question {i}: what is going on with the scheduler and why does the node hang so long?\nAnd a follow-up on a second line.")),
                1 => ("assistant", format!("{para}\n\n- first point: {para}\n- second point, short\n\n```\ncargo test -p kernel sched::{i}\n```\n\nSummary {i}.")),
                _ => ("system", format!("[notify] update {i}:\n- tab_{i} finished: {para}\nInspect with hrn mux screen.")),
            };
            json!({"role": role, "text": text, "timestamp_ms": NOW_MS})
        })
        .collect();
    serde_json::Value::Array(items)
}

pub fn tabs() -> Vec<TabDto> {
    let structured = |protocol: &str| json!({"kind": "structured", "protocol": protocol});
    let caps = json!({"structured": true, "streaming_thinking": true, "tool_approvals": true,
        "fork": true, "rewind": true, "compact": true, "ask_form": true, "switch_to_pty": true});
    vec![
        tab(
            json!({"id": "tab_dir", "index": 0, "title": "Director", "driver": "claude",
            "transport": structured("claude_stream_json"), "capabilities": caps,
            "cwd": "C:/work", "pane_id": "", "is_conductor": true, "role": "director",
            "status": "idle", "model": "claude-opus-5-5", "last_seq": 0,
            "cols": 120, "rows": 40, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_core_sd", "index": 1, "workspace_id": "ws_core",
            "title": "kernel lead", "driver": "hrn", "transport": structured("hrn_acp"),
            "capabilities": caps, "cwd": "C:/work/kernel", "pane_id": "", "role": "subdirector",
            "status": "working", "model": "claude-sonnet-5-5", "cols": 120, "rows": 40,
            "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_core_dag", "index": 2, "workspace_id": "ws_core",
            "title": "dag scheduler", "driver": "codex", "transport": structured("codex_app_server"),
            "capabilities": caps, "cwd": "C:/work/kernel", "pane_id": "", "role": "session",
            "status": "waiting_input", "attention": "approval", "pending_approvals": 1,
            "model": "gpt-5.5-codex", "cols": 120, "rows": 40,
            "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_core_shell", "index": 3, "workspace_id": "ws_core",
            "title": "cargo watch", "driver": "shell", "cwd": "C:/work/kernel",
            "pane_id": "pane_mock_1", "role": "session", "status": "working",
            "cols": 120, "rows": 32, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_web_sd", "index": 4, "workspace_id": "ws_web",
            "title": "web lead", "driver": "claude", "transport": structured("claude_stream_json"),
            "capabilities": caps, "cwd": "C:/work/atlas-web", "pane_id": "",
            "role": "subdirector", "status": "idle", "turn_done_at_ms": NOW_MS + 1,
            "cols": 120, "rows": 40, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_web_e2e", "index": 5, "workspace_id": "ws_web",
            "title": "e2e flake", "driver": "agy", "transport": structured("agy_acp"),
            "capabilities": caps, "cwd": "C:/work/atlas-web", "pane_id": "", "role": "session",
            "status": "error", "attention": "error", "cols": 120, "rows": 40,
            "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_ops_log", "index": 7, "workspace_id": "ws_ops",
            "title": "long transcript", "driver": "claude", "cwd": "C:/work/infra",
            "pane_id": "pane_mock_3", "role": "session", "status": "idle",
            "chat_history": long_history(120),
            "cols": 120, "rows": 32, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_ops_tf", "index": 6, "workspace_id": "ws_ops",
            "title": "terraform plan", "driver": "claude", "cwd": "C:/work/infra",
            "pane_id": "pane_mock_2", "role": "session", "status": "idle",
            "chat_history": [
                {"role": "user", "text": "plan the staging diff", "timestamp_ms": NOW_MS},
                {"role": "assistant", "text": "3 to add, 1 to change, 0 to destroy.", "timestamp_ms": NOW_MS},
                {"role": "user", "text": "Why is the NAT gateway recreated? That will drop egress for every worker in the cluster and I need a clear explanation of the blast radius before anything happens, including which services retry and which do not.", "timestamp_ms": NOW_MS},
                {"role": "assistant", "text": "Plan for staging is ready. Summary of the drift, grouped by module so it is easy to review before apply:\n\n- **network:** the NAT gateway in eu-central-1b is recreated because `subnet_id` moved to the shared VPC; this causes a 40 second egress gap for the workers, schedule it inside the maintenance window\n- **iam:** `aws_iam_role.ci` and `aws_iam_policy.ci` are new; the policy grants `s3:PutObject` on `arn:aws:s3:::atlas-assets-staging/*` only\n- **edge:** `aws_lambda_function.edge` changes runtime from nodejs18.x to nodejs22.x and memory from 256 to 512 MB\n\nVery long unbreakable token to test wrapping: C:/work/infra/modules/network/very/deep/path/that/keeps/going/and/going/main.tf\n\n```\nterraform apply -target=module.iam\nterraform apply\n```\n\nNothing is destroyed. Say the word and I will apply the IAM module first.", "timestamp_ms": NOW_MS},
                {"role": "user", "text": "ok apply iam only", "timestamp_ms": NOW_MS},
                {"role": "assistant", "text": "Plan for staging is ready. Summary of the drift, grouped by module so it is easy to review before apply:\n\n- **network:** the NAT gateway in eu-central-1b is recreated because `subnet_id` moved to the shared VPC; this causes a 40 second egress gap for the workers, schedule it inside the maintenance window\n- **iam:** `aws_iam_role.ci` and `aws_iam_policy.ci` are new; the policy grants `s3:PutObject` on `arn:aws:s3:::atlas-assets-staging/*` only\n- **edge:** `aws_lambda_function.edge` changes runtime from nodejs18.x to nodejs22.x and memory from 256 to 512 MB\n\nVery long unbreakable token to test wrapping: C:/work/infra/modules/network/very/deep/path/that/keeps/going/and/going/main.tf\n\n```\nterraform apply -target=module.iam\nterraform apply\n```\n\nNothing is destroyed. Say the word and I will apply the IAM module first.", "timestamp_ms": NOW_MS}
            ],
            "cols": 120, "rows": 32, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_ops_old", "index": 9, "workspace_id": "ws_ops",
            "title": "old migration", "driver": "shell", "cwd": "C:/work/infra",
            "pane_id": "", "role": "session", "status": "exited", "exit_code": 0,
            "cols": 120, "rows": 32, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_ops_pty", "index": 8, "workspace_id": "ws_ops",
            "title": "claude pty", "driver": "claude", "cwd": "C:/work/infra",
            "pane_id": "pane_mock_4", "role": "session", "status": "idle",
            "model": "claude-opus-5-5", "cols": 120, "rows": 32,
            "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
    ]
}

/// Full bodies behind the `ArtifactRef`s in the mock scripts.
pub fn artifact(tab_id: &str, artifact_id: &str) -> Option<ArtifactBody> {
    let (mime, text) = match (tab_id, artifact_id) {
        ("tab_web_sd", "art_tsc_1") => {
            let mut text = String::new();
            for i in 1..=400 {
                text.push_str(&format!(
                    "src/routes/page_{i:03}.tsx: checked {} symbols\n",
                    i * 7
                ));
            }
            text.push_str("Found 0 errors.\n");
            ("text/plain", text)
        }
        ("tab_web_sd", "art_diff_1") => {
            let mut text =
                String::from("--- a/src/router.ts\n+++ b/src/router.ts\n@@ -1,17 +1,42 @@\n");
            for i in 0..17 {
                text.push_str(&format!(
                    "-import {{ route{i} }} from './legacy/route{i}';\n"
                ));
            }
            for i in 0..42 {
                text.push_str(&format!(
                    "+export const route{i} = lazy(() => import('./routes/r{i}'));\n"
                ));
            }
            ("text/x-diff", text)
        }
        _ => return None,
    };
    Some(ArtifactBody {
        mime: mime.into(),
        bytes: text.len(),
        text,
        truncated: false,
    })
}

/// Persisted history plus a live tail for each structured mock tab.
pub fn tab_script(tab_id: &str) -> Vec<TabEventEnvelope> {
    let lead_with_ask;
    let raw = match tab_id {
        "tab_core_dag" => DAG_SCRIPT,
        "tab_core_sd" => {
            lead_with_ask = format!("{LEAD_SCRIPT}{ASK_SCRIPT}");
            lead_with_ask.as_str()
        }
        "tab_dir" => LEAD_SCRIPT,
        "tab_web_sd" => DONE_SCRIPT,
        "tab_web_e2e" => ERROR_SCRIPT,
        "tab_ops_pty" => PTY_SCRIPT,
        _ => return Vec::new(),
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let mut value: serde_json::Value = serde_json::from_str(line).expect("mock line");
            value["tab_id"] = json!(tab_id);
            value["timestamp_ms"] = json!(NOW_MS);
            serde_json::from_value(value).expect("mock envelope")
        })
        .collect()
}

/// Bytes a mock terminal shows: a short colored cargo session.
pub fn pane_bytes(pane_id: &str) -> Vec<u8> {
    let body = match pane_id {
        "pane_mock_2" => {
            "\x1b[1m$ terraform plan\x1b[0m\r\n\r\n  \x1b[32m+\x1b[0m aws_s3_bucket.assets\r\n  \x1b[32m+\x1b[0m aws_iam_role.ci\r\n  \x1b[32m+\x1b[0m aws_iam_policy.ci\r\n  \x1b[33m~\x1b[0m aws_lambda_function.edge\r\n\r\nPlan: 3 to add, 1 to change, 0 to destroy.\r\n$ "
        }
        _ => {
            "\x1b[1m$ cargo watch -x test\x1b[0m\r\n\x1b[32m   Compiling\x1b[0m hrn-kernel v0.4.0\r\n\x1b[32m    Finished\x1b[0m `test` profile in 4.21s\r\n\x1b[32m     Running\x1b[0m unittests src/lib.rs\r\n\r\nrunning 42 tests\r\ntest dag::tests::topo_order ... \x1b[32mok\x1b[0m\r\ntest dag::tests::cycle_rejected ... \x1b[32mok\x1b[0m\r\ntest sched::tests::fair_share ... \x1b[31mFAILED\x1b[0m\r\n\r\ntest result: \x1b[31mFAILED\x1b[0m. 41 passed; 1 failed\r\n\x1b[2m[watching for changes]\x1b[0m\r\n"
        }
    };
    body.as_bytes().to_vec()
}

const DAG_SCRIPT: &str = r#"
{"seq":1,"generation":1,"turn_id":"t1","event":{"type":"turn_start","turn_id":"t1","user_text":"Make the DAG scheduler respect per-node concurrency caps."}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"thinking_delta","delta":"The cap lives on NodeSpec but the ready queue ignores it. "}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"thinking_delta","delta":"Count running per node kind before dispatch.\n\nTwo places can enforce it: next_ready can skip a node whose kind is at its cap, or dispatch can refuse and requeue. Skipping in next_ready keeps the queue order stable and never spins.\n\nThe counter has to drop in complete() and in the cancel path, otherwise a cancelled node holds its slot forever. Run the sched tests first to see what already covers this."}}
{"seq":2,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"assistant_message","text":"Reading the scheduler and the node spec first.","thinking":"The cap lives on NodeSpec but the ready queue ignores it. Count running per node kind before dispatch.\n\nTwo places can enforce it: next_ready can skip a node whose kind is at its cap, or dispatch can refuse and requeue. Skipping in next_ready keeps the queue order stable and never spins.\n\nThe counter has to drop in complete() and in the cancel path, otherwise a cancelled node holds its slot forever. Run the sched tests first to see what already covers this."}}
{"seq":3,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_start","call_id":"c1","name":"read_file","arguments":"{\"path\":\"crates/kernel/src/dag.rs\"}"}}
{"seq":4,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_start","call_id":"c2","name":"read_file","arguments":"{\"path\":\"crates/kernel/src/sched.rs\"}"}}
{"seq":5,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_start","call_id":"c3","name":"grep","arguments":"{\"pattern\":\"max_concurrency\"}"}}
{"seq":6,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_done","call_id":"c1","name":"read_file","output":"412 lines","is_error":false,"duration_ms":4}}
{"seq":7,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_done","call_id":"c2","name":"read_file","output":"236 lines","is_error":false,"duration_ms":3}}
{"seq":8,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_done","call_id":"c3","name":"grep","output":"3 matches","is_error":false,"duration_ms":11}}
{"seq":9,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"tool_start","call_id":"c4","name":"shell","arguments":"{\"command\":\"cargo test -p hrn-kernel sched\"}"}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"tool_delta","call_id":"c4","delta":"   Compiling hrn-kernel v0.4.0\n"}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"tool_delta","call_id":"c4","delta":"running 6 tests\ntest sched::fair_share ... FAILED\n"}}
{"seq":10,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"tool_done","call_id":"c4","name":"shell","output":"   Compiling hrn-kernel v0.4.0\nrunning 6 tests\ntest sched::fair_share ... FAILED\ntest result: FAILED. 5 passed; 1 failed","is_error":true,"duration_ms":8120,"exit_code":101}}
{"seq":11,"generation":1,"turn_id":"t1","step_id":"s4","event":{"type":"file_diff","call_id":"c5","path":"crates/kernel/src/sched.rs","state":"proposed","unified_diff":"@@ -88,9 +88,14 @@ impl Scheduler {\n     fn next_ready(&mut self) -> Option<NodeId> {\n-        self.ready.pop_front()\n+        let pos = self.ready.iter().position(|id| {\n+            let spec = &self.dag[*id];\n+            let running = self.running.get(&spec.kind).copied().unwrap_or(0);\n+            spec.max_concurrency.is_none_or(|cap| running < cap)\n+        })?;\n+        self.ready.remove(pos)\n     }\n \n     fn dispatch(&mut self, id: NodeId) {\n-        self.inflight += 1;\n+        *self.running.entry(self.dag[id].kind).or_default() += 1;"}}
{"seq":12,"generation":1,"turn_id":"t1","step_id":"s4","event":{"type":"approval_requested","request":{"id":"ap_1","session_id":"sess_1","call_id":"c5","tool_name":"apply_patch","summary":"Edit crates/kernel/src/sched.rs (+6 -2)","targets":["crates/kernel/src/sched.rs"],"choices":["once","file","tool_session"],"tier":"write","expires_at_ms":1765400090000}}}
"#;

const LEAD_SCRIPT: &str = r#"
{"seq":1,"generation":1,"turn_id":"t1","event":{"type":"turn_start","turn_id":"t1","user_text":"Status of W5 across the kernel workspace?"}}
{"seq":2,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"todos_updated","phases":[{"name":"W5","tasks":[{"content":"Scheduler caps","status":"in_progress"},{"content":"Event replay after_seq","status":"completed"},{"content":"Approval tray wiring","status":"pending"}]}]}}
{"seq":3,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"subagent_activity","sub_id":"sub_a","role":"reviewer","status":"running","tier":"tier_b","summary":"Reviewing sched.rs diff"}}
{"seq":4,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"subagent_activity","sub_id":"sub_b","role":"tester","status":"completed","tier":"tier_c","summary":"replay suite green (38/38)"}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"text_delta","delta":"Two of three W5 items are moving. The scheduler cap patch waits for your approval in "}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"text_delta","delta":"dag scheduler; replay is done and green."}}
"#;

/// The kernel lead stops to ask which W5 fix lands first.
const ASK_SCRIPT: &str = r#"
{"seq":7,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"ask_requested","request":{"id":"ask_1","session_id":"sess_lead","form":{"items":[{"Text":{"kind":"Para","text":"The scheduler cap patch and the replay cursor both touch sched.rs, so one has to land first."}},{"Field":{"name":"first","question":"Which fix should land first?","required":true,"kind":"One","options":[{"label":"Scheduler caps","value":"caps","checked":true},{"label":"Replay cursor","value":"replay","checked":false},{"label":"Both in one PR","value":"both","checked":false}],"other":false}},{"Field":{"name":"note","question":"Anything the reviewer should know?","required":false,"kind":{"Text":{"input":"text","multiline":false,"value":"","placeholder":"Optional","min":null,"max":null,"min_len":null,"max_len":null,"pattern":null,"title":null}},"options":[],"other":false}}]}}}}
"#;

const DONE_SCRIPT: &str = r#"
{"seq":1,"generation":1,"turn_id":"t1","event":{"type":"turn_start","turn_id":"t1","user_text":"Bump the router and fix the type errors."}}
{"seq":2,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"tool_start","call_id":"c1","name":"shell","arguments":"{\"command\":\"pnpm tsc --noEmit\"}"}}
{"seq":3,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"tool_update","call_id":"c1","status":"running","title":"pnpm tsc --noEmit","kind":"execute"}}
{"seq":4,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"tool_done","call_id":"c1","name":"shell","output":"src/routes/page_399.tsx: checked 2793 symbols\nsrc/routes/page_400.tsx: checked 2800 symbols\nFound 0 errors.","is_error":false,"duration_ms":5310,"exit_code":0,"artifact":{"id":"art_tsc_1","bytes":18259,"mime":"text/plain"}}}
{"seq":5,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_start","call_id":"c2","name":"Edit","arguments":"{\"file_path\":\"C:/work/atlas-web/src/router.ts\"}"}}
{"seq":6,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_update","call_id":"c2","status":"pending","title":"Edit src/router.ts","kind":"edit"}}
{"seq":7,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"file_diff","call_id":"c2","path":"C:/work/atlas-web/src/router.ts","state":"applied","unified_diff":"@@ -1,17 +1,42 @@\n-import { route0 } from './legacy/route0';\n-import { route1 } from './legacy/route1';\n+export const route0 = lazy(() => import('./routes/r0'));","added":42,"removed":17,"artifact":{"id":"art_diff_1","bytes":3303,"mime":"text/x-diff"}}}
{"seq":8,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_update","call_id":"c2","status":"ok"}}
{"seq":9,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_done","call_id":"c2","name":"Edit","output":"ok","is_error":false,"duration_ms":38}}
{"seq":10,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"assistant_message","text":"Router bumped to 7.2, four call sites updated, tsc is clean."}}
{"seq":11,"generation":1,"turn_id":"t1","event":{"type":"turn_done","turn_id":"t1","model":"claude-sonnet-5-5","text":"","usage":{"prompt_tokens":48211,"completion_tokens":1934,"total_tokens":50145},"context_window":200000,"context_used":41802}}
"#;

/// What a PTY claude tab streams once the daemon tails its JSONL transcript.
const PTY_SCRIPT: &str = r#"
{"seq":1,"generation":0,"turn_id":"p1","event":{"type":"turn_start","turn_id":"p1","user_text":"Why does terraform want to replace the NAT gateway?"}}
{"seq":2,"generation":0,"turn_id":"p1","step_id":"u1","event":{"type":"tool_start","call_id":"toolu_1","name":"Read","arguments":"{\"file_path\":\"C:/work/infra/modules/network/main.tf\"}"}}
{"seq":3,"generation":0,"turn_id":"p1","step_id":"u1","event":{"type":"tool_done","call_id":"toolu_1","name":"Read","output":"212 lines","is_error":false,"duration_ms":2000}}
{"seq":4,"generation":0,"turn_id":"p1","step_id":"u2","event":{"type":"file_diff","call_id":"toolu_2","path":"C:/work/infra/modules/network/main.tf","state":"applied","unified_diff":"@@ -40,3 +40,4 @@\n resource \"aws_nat_gateway\" \"b\" {\n-  subnet_id = var.subnet_b\n+  subnet_id = var.shared_subnet_b\n+  lifecycle { create_before_destroy = true }\n }"}}
{"seq":5,"generation":0,"turn_id":"p1","step_id":"u3","event":{"type":"assistant_message","text":"`subnet_id` moved to the shared VPC, so the gateway is replaced. I added `create_before_destroy` to keep egress up during the swap."}}
{"seq":6,"generation":0,"turn_id":"p1","event":{"type":"turn_done","turn_id":"p1","model":"claude-opus-5-5","text":"","usage":{"prompt_tokens":31877,"completion_tokens":812,"total_tokens":32689}}}
"#;

const ERROR_SCRIPT: &str = r#"
{"seq":1,"generation":1,"turn_id":"t1","event":{"type":"turn_start","turn_id":"t1","user_text":"Find why checkout.spec flakes on CI."}}
{"seq":2,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"tool_start","call_id":"c1","name":"shell","arguments":"{\"command\":\"pnpm playwright test checkout --repeat-each 20\"}"}}
{"seq":3,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"tool_done","call_id":"c1","name":"shell","output":"17 passed, 3 failed: timeout waiting for #pay","is_error":true,"duration_ms":91200,"exit_code":1}}
{"seq":4,"generation":1,"turn_id":"t1","event":{"type":"turn_error","turn_id":"t1","code":"context_window","message":"trace output exceeded the context window"}}
"#;

/// What `GET /v1/mux/config` answers in the mock fleet.
pub fn config() -> serde_json::Value {
    json!({
        "configured": true,
        "startup": "monitor",
        "director": {"driver": "claude", "model": "claude-opus-5-5", "auto_start": false},
        "subdirector": {"driver": "claude", "auto_start": false},
        "default_session_driver": "claude",
        "persist_workspaces": true,
        "persist_sessions": true,
        "max_tabs_per_workspace": 8,
        "max_total_tabs": 24,
        "orchestrator_notify": true,
        "notify_max_per_hour": 30,
        "notify_sound": "background",
        "workspaces": [{"id": "ws_core", "cwd": "C:/work/kernel"}],
        "detected_drivers": [
            {"driver": "claude", "available": true, "detail": "found on PATH"},
            {"driver": "codex", "available": true, "detail": "found on PATH"},
            {"driver": "agy", "available": true, "detail": "found on PATH"},
            {"driver": "hrn", "available": true, "detail": "built-in"},
            {"driver": "shell", "available": true, "detail": "built-in"}
        ]
    })
}

/// Answers fleet operations for `--mock` the way the daemon would, as mux events, so the
/// UI goes through the same update path as with a live daemon.
#[derive(Default)]
pub struct MockDaemon {
    next_id: u64,
}

fn basename(path: &str) -> String {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_owned()
}

impl MockDaemon {
    fn fresh_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}_m{}", self.next_id)
    }

    pub fn apply(
        &mut self,
        op: &MuxOp,
        store: &Store,
        now_ms: u64,
    ) -> Result<Vec<MuxEvent>, String> {
        op.request()?;
        let find_tab = |id: &str| {
            store
                .tab(id)
                .cloned()
                .ok_or_else(|| format!("unknown tab {id}"))
        };
        let find_ws = |id: &str| {
            store
                .workspace(id)
                .cloned()
                .ok_or_else(|| format!("unknown workspace {id}"))
        };
        let updated = |mut tab: TabDto, f: &dyn Fn(&mut TabDto)| {
            f(&mut tab);
            tab.updated_at_ms = now_ms;
            MuxEvent::TabUpdated { tab: Box::new(tab) }
        };
        Ok(match op {
            MuxOp::CreateWorkspace(req) => {
                if req.cwd.trim().is_empty() {
                    return Err("a workspace needs a directory".into());
                }
                let index = store
                    .workspaces
                    .iter()
                    .map(|w| w.index + 1)
                    .max()
                    .unwrap_or(0);
                vec![MuxEvent::WorkspaceCreated {
                    workspace: WorkspaceDto {
                        id: self.fresh_id("ws"),
                        index,
                        name: req.name.clone().unwrap_or_else(|| basename(&req.cwd)),
                        cwd: req.cwd.clone(),
                        git_branch: None,
                        created_at_ms: now_ms,
                        updated_at_ms: now_ms,
                    },
                }]
            }
            MuxOp::RenameWorkspace { id, name } => {
                let mut ws = find_ws(id)?;
                ws.name.clone_from(name);
                ws.updated_at_ms = now_ms;
                vec![MuxEvent::WorkspaceUpdated { workspace: ws }]
            }
            MuxOp::CloseWorkspace { id } => {
                find_ws(id)?;
                let mut events: Vec<MuxEvent> = store
                    .tabs
                    .iter()
                    .filter(|t| t.workspace_id.as_deref() == Some(id.as_str()))
                    .map(|t| MuxEvent::TabClosed {
                        tab_id: t.id.clone(),
                    })
                    .collect();
                events.push(MuxEvent::WorkspaceClosed {
                    workspace_id: id.clone(),
                });
                events
            }
            MuxOp::CreateTab(req) => vec![MuxEvent::TabCreated {
                tab: Box::new(self.new_tab(req, store, now_ms)),
            }],
            MuxOp::RenameTab { id, title } => {
                vec![updated(find_tab(id)?, &|t| t.title.clone_from(title))]
            }
            MuxOp::RestartTab { id, .. } => vec![updated(find_tab(id)?, &|t| {
                t.status = TabStatus::Idle;
                t.exit_code = None;
                t.attention = crate::protocol::TabAttention::None;
            })],
            MuxOp::CloseTab { id } => {
                find_tab(id)?;
                vec![MuxEvent::TabClosed { tab_id: id.clone() }]
            }
            MuxOp::PruneTabs => store
                .tabs
                .iter()
                .filter(|t| is_prunable(t))
                .map(|t| MuxEvent::TabClosed {
                    tab_id: t.id.clone(),
                })
                .collect(),
            MuxOp::Cancel { id } => vec![updated(find_tab(id)?, &|t| {
                t.status = TabStatus::Idle;
            })],
            MuxOp::PaneInput { pane_id, .. } => {
                let tab = store
                    .tabs
                    .iter()
                    .find(|t| &t.pane_id == pane_id)
                    .cloned()
                    .ok_or_else(|| format!("unknown pane {pane_id}"))?;
                vec![updated(tab, &|t| t.status = TabStatus::Idle)]
            }
            MuxOp::CancelQueued { id, queued_id } => {
                let tab = find_tab(id)?;
                if !tab.queued_prompts.iter().any(|q| &q.id == queued_id) {
                    return Err(format!("no queued prompt {queued_id}"));
                }
                vec![updated(tab, &|t| {
                    t.queued_prompts.retain(|q| &q.id != queued_id)
                })]
            }
            MuxOp::SteerQueued { id, queued_id } => {
                let tab = find_tab(id)?;
                let pos = tab
                    .queued_prompts
                    .iter()
                    .position(|q| &q.id == queued_id)
                    .ok_or_else(|| format!("no queued prompt {queued_id}"))?;
                vec![updated(tab, &|t| {
                    let mut item = t.queued_prompts.remove(pos);
                    item.steer = true;
                    t.queued_prompts.insert(0, item);
                    t.status = TabStatus::Idle;
                })]
            }
        })
    }

    fn new_tab(&mut self, req: &CreateTabRequest, store: &Store, now_ms: u64) -> TabDto {
        let workspace_id = req.workspace_id.clone().or_else(|| {
            store
                .workspaces
                .iter()
                .find(|w| w.cwd == req.cwd)
                .map(|w| w.id.clone())
        });
        let title = req.title.clone().unwrap_or_else(|| match req.role {
            TabRole::Subdirector => "Sub-director".into(),
            TabRole::Director => "Director".into(),
            _ => basename(&req.cwd),
        });
        let chat: Vec<serde_json::Value> = req
            .initial_prompt
            .iter()
            .map(|p| json!({"role": "user", "text": p, "timestamp_ms": now_ms}))
            .collect();
        let pane = self.fresh_id("pane");
        tab(json!({
            "id": self.fresh_id("tab"),
            "index": store.tabs.iter().map(|t| t.index + 1).max().unwrap_or(0),
            "workspace_id": workspace_id,
            "title": title,
            "driver": req.driver,
            "cwd": req.cwd,
            "pane_id": pane,
            "role": req.role,
            "status": if chat.is_empty() { "idle" } else { "working" },
            "model": req.model,
            "chat_history": chat,
            "cols": 120, "rows": 32,
            "created_at_ms": now_ms, "updated_at_ms": now_ms,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{AgentDriverKind, CreateWorkspaceRequest, RestartTabRequest};

    fn store() -> Store {
        let mut store = Store::default();
        store.set_snapshot(workspaces(), tabs());
        store
    }

    fn run(daemon: &mut MockDaemon, store: &mut Store, op: MuxOp) {
        for event in daemon.apply(&op, store, NOW_MS).unwrap() {
            store.apply_mux(&event);
        }
    }

    #[test]
    fn every_operation_changes_the_mock_fleet() {
        let mut store = store();
        let mut daemon = MockDaemon::default();
        run(
            &mut daemon,
            &mut store,
            MuxOp::CreateWorkspace(CreateWorkspaceRequest {
                cwd: "C:/work/new-thing".into(),
                name: None,
            }),
        );
        let ws = store.workspaces.last().unwrap().clone();
        assert_eq!(ws.name, "new-thing");

        for driver in AgentDriverKind::ALL {
            run(
                &mut daemon,
                &mut store,
                MuxOp::CreateTab(CreateTabRequest {
                    driver,
                    cwd: ws.cwd.clone(),
                    workspace_id: None,
                    title: None,
                    model: None,
                    role: TabRole::Session,
                    initial_prompt: Some("hi".into()),
                    transport: None,
                    auto_approve: None,
                }),
            );
        }
        let created: Vec<&TabDto> = store
            .tabs
            .iter()
            .filter(|t| t.workspace_id.as_deref() == Some(ws.id.as_str()))
            .collect();
        assert_eq!(created.len(), 5);
        assert!(created.iter().all(|t| t.status == TabStatus::Working));
        let id = created[0].id.clone();

        run(&mut daemon, &mut store, MuxOp::Cancel { id: id.clone() });
        assert_eq!(store.tab(&id).unwrap().status, TabStatus::Idle);
        run(
            &mut daemon,
            &mut store,
            MuxOp::RenameTab {
                id: id.clone(),
                title: "renamed".into(),
            },
        );
        assert_eq!(store.tab(&id).unwrap().title, "renamed");

        run(
            &mut daemon,
            &mut store,
            MuxOp::RestartTab {
                id: "tab_web_e2e".into(),
                req: RestartTabRequest::default(),
            },
        );
        assert_eq!(store.tab("tab_web_e2e").unwrap().status, TabStatus::Idle);

        assert!(store.tab("tab_ops_old").is_some());
        run(&mut daemon, &mut store, MuxOp::PruneTabs);
        assert!(store.tab("tab_ops_old").is_none());

        run(&mut daemon, &mut store, MuxOp::CloseTab { id: id.clone() });
        assert!(store.tab(&id).is_none());

        run(
            &mut daemon,
            &mut store,
            MuxOp::CloseWorkspace { id: ws.id.clone() },
        );
        assert!(store.workspace(&ws.id).is_none());
        assert!(
            store
                .tabs
                .iter()
                .all(|t| t.workspace_id.as_deref() != Some(ws.id.as_str()))
        );
    }

    #[test]
    fn unknown_targets_are_errors() {
        let store = store();
        let mut daemon = MockDaemon::default();
        assert!(
            daemon
                .apply(
                    &MuxOp::CloseTab {
                        id: "tab_nope".into()
                    },
                    &store,
                    0
                )
                .is_err()
        );
        assert!(
            daemon
                .apply(
                    &MuxOp::CloseWorkspace {
                        id: "ws_nope".into()
                    },
                    &store,
                    0
                )
                .is_err()
        );
    }
}
