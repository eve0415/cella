//! Cost of the RFC 7386 merge-patch helpers that Claude config sync runs on
//! every change to `~/.claude.json`, on the agent and on the daemon.
//!
//! The document is dominated by its `projects` map, which grows with every
//! workspace Claude Code has opened; a change usually touches one key. The
//! cost that matters is therefore how the helpers scale with the size of the
//! untouched remainder.

use serde_json::{Map, Value, json};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}

/// Projects in the synthetic document: a fresh install through a heavy user.
const PROJECTS: &[usize] = &[10, 100, 1000];

fn project(i: usize) -> Value {
    json!({
        "allowedTools": ["Bash(git status)", "Read", format!("Edit(src/{i}/**)")],
        "history": (0..20).map(|h| json!({
            "display": format!("prompt {h} for project {i} with some typical length text"),
            "pastedContents": {},
        })).collect::<Vec<_>>(),
        "mcpServers": {"fs": {"command": "npx", "args": ["-y", "server-fs", format!("/w/{i}")]}},
        "hasTrustDialogAccepted": true,
        "lastCost": 0.25,
        "lastSessionId": format!("00000000-0000-0000-0000-{i:012}"),
    })
}

fn document(projects: usize) -> Value {
    let mut map = Map::new();
    for i in 0..projects {
        map.insert(format!("/workspaces/project-{i}"), project(i));
    }
    json!({
        "numStartups": 42,
        "theme": "dark",
        "userID": "abc123",
        "tipsHistory": {"a": 1, "b": 2},
        "projects": map,
    })
}

/// The same document with one counter bumped inside one project: the common
/// shape of a Claude Code write.
fn edited(doc: &Value) -> Value {
    let mut out = doc.clone();
    out["numStartups"] = json!(43);
    out["projects"]["/workspaces/project-0"]["lastCost"] = json!(0.5);
    out
}

#[divan::bench(args = PROJECTS)]
fn merge_small_patch_in_place(bencher: divan::Bencher, projects: usize) {
    let base = document(projects);
    let patch = cella_env::claude_code::diff_merge_patch(&base, &edited(&base));
    bencher
        .with_inputs(|| base.clone())
        .bench_local_values(|mut doc| {
            cella_env::claude_code::merge_patch_in_place(
                divan::black_box(&mut doc),
                divan::black_box(&patch),
            );
            doc
        });
}

#[divan::bench(args = PROJECTS)]
fn diff_small_change(bencher: divan::Bencher, projects: usize) {
    let base = document(projects);
    let new = edited(&base);
    bencher.bench(|| {
        cella_env::claude_code::diff_merge_patch(divan::black_box(&base), divan::black_box(&new))
    });
}
