use ronin_agent_core::*;
use serde_json::json;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn require_success<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("unexpected failure: {error:?}"),
    }
}

#[tokio::test]
async fn read_and_edit_tools_keep_workspace_contracts() {
    let dir = require_success(tempdir());
    require_success(std::fs::write(dir.path().join("a.txt"), "one\ntwo\n"));
    let read = require_success(create_read_only_tools(dir.path())).remove(0);
    let result = read
        .execute(
            &json!({"path":"a.txt","offset":2}),
            &CancellationToken::new(),
        )
        .await;
    assert!(!result.is_error);
    assert!(result.result.contains("2: two"));
    let edit = require_success(create_mutation_tools(dir.path())).remove(1);
    let result = edit
        .execute(
            &json!({"path":"a.txt","old_string":"two","new_string":"three"}),
            &CancellationToken::new(),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(
        require_success(std::fs::read_to_string(dir.path().join("a.txt"))),
        "one\nthree\n"
    );
}

#[tokio::test]
async fn rejects_secret_and_parent_paths() {
    let dir = require_success(tempdir());
    require_success(std::fs::write(dir.path().join(".env"), "TOKEN=secret"));
    let read = require_success(create_read_only_tools(dir.path())).remove(0);
    assert!(
        read.execute(&json!({"path":".env"}), &CancellationToken::new())
            .await
            .is_error
    );
    let write = require_success(create_mutation_tools(dir.path())).remove(0);
    assert!(
        write
            .execute(
                &json!({"path":"../escape","content":"x"}),
                &CancellationToken::new()
            )
            .await
            .is_error
    );
}

#[tokio::test]
async fn write_file_can_create_a_new_nonignored_file() {
    let dir = require_success(tempdir());
    require_success(std::fs::write(
        dir.path().join(".gitignore"),
        "ignored.txt\n",
    ));
    let write = require_success(create_mutation_tools(dir.path())).remove(0);
    let created = write
        .execute(
            &json!({"path":"new.txt","content":""}),
            &CancellationToken::new(),
        )
        .await;
    assert!(!created.is_error, "{}", created.result);
    assert_eq!(
        require_success(std::fs::read_to_string(dir.path().join("new.txt"))),
        ""
    );
    let ignored = write
        .execute(
            &json!({"path":"ignored.txt","content":"no"}),
            &CancellationToken::new(),
        )
        .await;
    assert!(ignored.is_error);
}

#[tokio::test]
async fn native_changes_can_be_diffed_and_undone_without_overwriting_newer_work() {
    let dir = require_success(tempdir());
    require_success(std::fs::write(dir.path().join("a.txt"), "before\n"));
    let write = require_success(create_mutation_tools(dir.path())).remove(0);
    let result = write
        .execute(
            &json!({"path":"a.txt","content":"after\n"}),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(result.metadata.file_changes.len(), 1);
    let changes = result.metadata.file_changes;
    let diff = diff_file_changes(&changes);
    assert!(diff.contains("-before"));
    assert!(diff.contains("+after"));
    assert_eq!(
        require_success(undo_file_changes(dir.path(), &changes)),
        ["a.txt"]
    );
    assert_eq!(
        require_success(std::fs::read_to_string(dir.path().join("a.txt"))),
        "before\n"
    );

    require_success(std::fs::write(
        dir.path().join("a.txt"),
        "newer user work\n",
    ));
    assert!(undo_file_changes(dir.path(), &changes).is_err());
    assert_eq!(
        require_success(std::fs::read_to_string(dir.path().join("a.txt"))),
        "newer user work\n"
    );
}

#[tokio::test]
async fn undo_removes_a_file_created_by_a_native_edit() {
    let dir = require_success(tempdir());
    let write = require_success(create_mutation_tools(dir.path())).remove(0);
    let result = write
        .execute(
            &json!({"path":"created.txt","content":"temporary\n"}),
            &CancellationToken::new(),
        )
        .await;
    require_success(undo_file_changes(dir.path(), &result.metadata.file_changes));
    assert!(!dir.path().join("created.txt").exists());
}

#[tokio::test]
async fn mutations_accept_empty_strings_but_reject_missing_or_non_string_values() {
    let dir = require_success(tempdir());
    let path = dir.path().join("a.txt");
    let tools = require_success(create_mutation_tools(dir.path()));
    let cancel = CancellationToken::new();
    for (tool, mut args, field, remaining) in [
        (&tools[0], json!({"path":"a.txt"}), "content", ""),
        (
            &tools[1],
            json!({"path":"a.txt","old_string":"two"}),
            "new_string",
            "one",
        ),
        (
            &tools[2],
            json!({"path":"a.txt","edits":[{"old_string":"two"}]}),
            "new_string",
            "one",
        ),
    ] {
        require_success(std::fs::write(&path, "onetwo"));
        assert!(tool.execute(&args, &cancel).await.is_error, "{args}");
        assert_eq!(require_success(std::fs::read_to_string(&path)), "onetwo");
        for (value, should_fail) in [(json!(42), true), (json!(""), false)] {
            if args.get("edits").is_some() {
                args["edits"][0][field] = value;
            } else {
                args[field] = value;
            }
            let result = tool.execute(&args, &cancel).await;
            if result.is_error {
                assert_eq!(require_success(std::fs::read_to_string(&path)), "onetwo");
            }
            assert_eq!(result.is_error, should_fail, "{args}: {}", result.result);
        }
        assert_eq!(require_success(std::fs::read_to_string(&path)), remaining);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_reads_through_secret_aliases_and_writes_to_dangling_links() {
    use std::os::unix::fs::symlink;

    let dir = require_success(tempdir());
    let root = dir.path();
    require_success(std::fs::write(root.join(".env"), "private"));
    require_success(symlink(".env", root.join("notes.txt")));
    require_success(symlink("missing.txt", root.join("dangling.txt")));
    let cancel = CancellationToken::new();
    let read = require_success(create_read_only_tools(root)).remove(0);
    assert!(
        read.execute(&json!({"path":"notes.txt"}), &cancel)
            .await
            .is_error
    );
    let write = require_success(create_mutation_tools(root)).remove(0);
    assert!(
        write
            .execute(&json!({"path":"dangling.txt","content":"text"}), &cancel)
            .await
            .is_error
    );
    assert!(root.join("dangling.txt").is_symlink());
    assert!(!root.join("missing.txt").exists());
}

#[tokio::test]
async fn list_and_grep_filter_secrets_relative_to_workspace_root() {
    let dir = require_success(tempdir());
    let root = dir.path().join("credentials/secrets/project");
    require_success(std::fs::create_dir_all(&root));
    for file in ["safe.txt", ".env"] {
        require_success(std::fs::write(root.join(file), "needle"));
    }
    let tools = require_success(create_read_only_tools(&root));
    for (tool, args) in [
        (&tools[1], json!({"path":"."})),
        (&tools[3], json!({"pattern":"needle"})),
    ] {
        let result = tool.execute(&args, &CancellationToken::new()).await;
        assert!(!result.is_error, "{}", result.result);
        assert!(result.result.contains("safe.txt"), "{}", result.result);
        assert!(!result.result.contains(".env"));
    }
}

#[tokio::test]
async fn undo_reverses_sequential_edits_to_one_path_and_preserves_external_changes() {
    let dir = require_success(tempdir());
    let path = dir.path().join("a.txt");
    require_success(std::fs::write(&path, "first"));
    let edit = require_success(create_mutation_tools(dir.path())).remove(1);
    let mut changes = Vec::new();
    for (old, new) in [("first", "second"), ("second", "third")] {
        let result = edit
            .execute(
                &json!({"path":"a.txt","old_string":old,"new_string":new}),
                &CancellationToken::new(),
            )
            .await;
        assert!(!result.is_error, "{}", result.result);
        changes.extend(result.metadata.file_changes);
    }
    assert_eq!(changes.len(), 2);
    require_success(std::fs::write(&path, "external"));
    assert!(undo_file_changes(dir.path(), &changes).is_err());
    assert_eq!(require_success(std::fs::read_to_string(&path)), "external");
    require_success(std::fs::write(&path, "third"));
    require_success(undo_file_changes(dir.path(), &changes));
    assert_eq!(require_success(std::fs::read_to_string(&path)), "first");
}

#[test]
fn undo_rejects_an_external_change_between_edits() {
    let dir = require_success(tempdir());
    let path = dir.path().join("a.txt");
    require_success(std::fs::write(&path, "C"));
    let changes = [("A", "B"), ("X", "C")].map(|(before, after)| FileChange {
        path: "a.txt".into(),
        before: Some(before.into()),
        after: after.into(),
    });

    let Err(error) = undo_file_changes(dir.path(), &changes) else {
        panic!("undo accepted a broken edit chain");
    };
    assert!(error.message.contains("changed between edits"));
    assert!(error.restored_paths.is_empty());
    assert_eq!(require_success(std::fs::read_to_string(path)), "C");
}

#[tokio::test]
async fn undo_restores_a_file_ignored_after_the_edit() {
    let dir = require_success(tempdir());
    let path = dir.path().join("a.txt");
    require_success(std::fs::write(&path, "original"));
    let write = require_success(create_mutation_tools(dir.path())).remove(0);
    let result = write
        .execute(
            &json!({"path":"a.txt","content":"edited"}),
            &CancellationToken::new(),
        )
        .await;
    assert!(!result.is_error, "{}", result.result);
    require_success(std::fs::write(dir.path().join(".gitignore"), "a.txt\n"));
    require_success(undo_file_changes(dir.path(), &result.metadata.file_changes));
    assert_eq!(require_success(std::fs::read_to_string(path)), "original");
}

#[cfg(unix)]
async fn check_grandchild_cleanup(should_cancel: bool) {
    use tokio::time::{sleep, timeout, Duration};

    let dir = require_success(tempdir());
    let bash = require_success(create_bash_tool(dir.path()));
    let cancel = CancellationToken::new();
    let ready = dir.path().join("ready");
    // Keep the shell waiting so the background subshell is a distinct process.
    let args = json!({
        "command": "( : > ready; sleep 2; : > survived ) & wait",
        "timeout_seconds": if should_cancel { 5 } else { 1 }
    });
    let monitor = async {
        require_success(
            timeout(Duration::from_secs(3), async {
                while !ready.exists() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await,
        );
        if should_cancel {
            cancel.cancel();
        }
        // A surviving subshell writes its marker two seconds after signalling readiness.
        sleep(Duration::from_millis(2250)).await;
    };
    let (result, ()) = tokio::join!(bash.execute(&args, &cancel), monitor);
    assert!(result.is_error);
    assert_eq!(
        result.result,
        if should_cancel {
            "Command aborted."
        } else {
            "Command timed out."
        }
    );
    assert!(!dir.path().join("survived").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn bash_timeout_kills_grandchild() {
    check_grandchild_cleanup(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn bash_cancellation_kills_grandchild() {
    check_grandchild_cleanup(true).await;
}

#[cfg(unix)]
#[tokio::test]
async fn bash_drains_and_truncates_both_large_output_streams() {
    let dir = require_success(tempdir());
    let bash = require_success(create_bash_tool(dir.path()));
    let result = bash.execute(&json!({
        "command": "emit() { dd if=/dev/zero bs=65536 count=17 2>/dev/null; }; printf out; emit && { printf err; emit; } >&2",
        "timeout_seconds": 5
    }), &CancellationToken::new()).await;
    assert!(!result.is_error, "{}", result.result);
    assert_eq!(result.metadata.exit_code, Some(0));
    assert!(result.metadata.truncated);
    for (stream, prefix) in [
        (result.metadata.stdout, "out"),
        (result.metadata.stderr, "err"),
    ] {
        let Some(text) = stream else {
            panic!("missing {prefix} stream")
        };
        assert!(text.starts_with(prefix));
        assert_eq!(text.len(), 24_000);
    }
}

#[tokio::test]
async fn ignore_rules_follow_the_ancestor_chain_without_leaking_into_siblings() {
    let dir = require_success(tempdir());
    let root = dir.path();
    for folder in ["a/b", "c"] {
        require_success(std::fs::create_dir_all(root.join(folder)));
    }
    for (file, content) in [
        (".gitignore", "*.log\n!keep.log\n"),
        ("a/.roninignore", "hidden.txt\n"),
        // A deeper file re-includes what its parent ignored, but only beneath itself.
        ("a/b/.gitignore", "!hidden.txt\n"),
        ("x.log", "x"),
        ("keep.log", "x"),
        ("a/hidden.txt", "x"),
        ("a/visible.txt", "x"),
        ("a/b/hidden.txt", "x"),
        ("c/hidden.txt", "x"),
    ] {
        require_success(std::fs::write(root.join(file), content));
    }
    let tools = require_success(create_read_only_tools(root));
    let cancel = CancellationToken::new();
    for (path, should_be_ignored) in [
        ("x.log", true),
        ("keep.log", false),
        ("a/hidden.txt", true),
        ("a/visible.txt", false),
        ("a/b/hidden.txt", false),
        ("c/hidden.txt", false),
    ] {
        let result = tools[0].execute(&json!({ "path": path }), &cancel).await;
        assert_eq!(
            result.is_error, should_be_ignored,
            "{path}: {}",
            result.result
        );
        if should_be_ignored {
            assert!(
                result.result.contains("ignored"),
                "{path}: {}",
                result.result
            );
        }
    }
    for (path, present, absent) in [
        (".", &["keep.log", "a/", "c/"][..], &["x.log"][..]),
        ("a", &["visible.txt", "b/"][..], &["hidden.txt"][..]),
        ("a/b", &["hidden.txt"][..], &[][..]),
        ("c", &["hidden.txt"][..], &[][..]),
    ] {
        let result = tools[1].execute(&json!({ "path": path }), &cancel).await;
        assert!(!result.is_error, "{path}: {}", result.result);
        let entries: Vec<&str> = result.result.lines().skip(1).collect();
        for name in present {
            assert!(
                entries.contains(name),
                "{path} should list {name}: {entries:?}"
            );
        }
        for name in absent {
            assert!(
                !entries.contains(name),
                "{path} should hide {name}: {entries:?}"
            );
        }
    }
    let write = require_success(create_mutation_tools(root)).remove(0);
    for (path, should_be_ignored) in [
        ("a/new/hidden.txt", true),
        ("c/new/hidden.txt", false),
        ("new.log", true),
    ] {
        let result = write
            .execute(&json!({ "path": path, "content": "x" }), &cancel)
            .await;
        assert_eq!(
            result.is_error, should_be_ignored,
            "{path}: {}",
            result.result
        );
    }
}

#[tokio::test]
async fn list_dir_applies_ignore_files_inside_the_listed_directory() {
    let dir = require_success(tempdir());
    let folder = dir.path().join("pkg");
    require_success(std::fs::create_dir_all(folder.join("build")));
    require_success(std::fs::write(folder.join(".gitignore"), "build/\n"));
    require_success(std::fs::write(folder.join("lib.rs"), "x"));
    let list = require_success(create_read_only_tools(dir.path())).remove(1);
    let result = list
        .execute(&json!({ "path": "pkg" }), &CancellationToken::new())
        .await;
    assert!(!result.is_error, "{}", result.result);
    assert!(result.result.contains("lib.rs"), "{}", result.result);
    assert!(!result.result.contains("build/"), "{}", result.result);
}

#[test]
fn detect_secret_finds_aws_keys_case_insensitively() {
    for text in [
        "AWS_SECRET_ACCESS_KEY=abc",
        "export aws_secret_access_key=abc",
        "prefix Aws_Secret_Access_Key=",
    ] {
        assert_eq!(detect_secret(text), Some("AWS secret"), "{text}");
    }
    assert_eq!(detect_secret("aws_secret_access_key is unset"), None);
    assert_eq!(
        detect_secret("-----BEGIN PRIVATE KEY----- AWS_SECRET_ACCESS_KEY="),
        Some("private key")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn bash_withholds_secrets_found_only_in_stderr() {
    let dir = require_success(tempdir());
    let bash = require_success(create_bash_tool(dir.path()));
    let result = bash
        .execute(
            &json!({ "command": "printf clean; printf 'AWS_%s=x' SECRET_ACCESS_KEY >&2" }),
            &CancellationToken::new(),
        )
        .await;
    assert!(result.is_error);
    assert!(
        result.result.contains("withheld") && result.result.contains("AWS secret"),
        "{}",
        result.result
    );
}

#[tokio::test]
async fn long_results_truncate_on_character_boundaries() {
    let dir = require_success(tempdir());
    let read = require_success(create_read_only_tools(dir.path())).remove(0);
    let cancel = CancellationToken::new();
    // "a.txt (lines 1-1 of 1)\n1: " is 26 characters, leaving 29,974 for the line itself.
    for (line_chars, should_truncate) in [(29_974, false), (29_975, true)] {
        require_success(std::fs::write(
            dir.path().join("a.txt"),
            "é".repeat(line_chars),
        ));
        let result = read.execute(&json!({ "path": "a.txt" }), &cancel).await;
        assert!(!result.is_error, "{}", result.result);
        let truncated = result.result.ends_with("\n[result truncated]");
        assert_eq!(truncated, should_truncate, "{line_chars}");
        let expected_chars = if should_truncate { 30_019 } else { 30_000 };
        assert_eq!(result.result.chars().count(), expected_chars);
    }
    // Mixed 1-4 byte characters must never be split mid-codepoint.
    require_success(std::fs::write(
        dir.path().join("a.txt"),
        "a日🙂é".repeat(10_000),
    ));
    let result = read.execute(&json!({ "path": "a.txt" }), &cancel).await;
    assert!(result.result.ends_with("\n[result truncated]"));
    assert_eq!(result.result.chars().count(), 30_019);
}

#[tokio::test]
async fn edit_file_requires_exactly_one_match() {
    let dir = require_success(tempdir());
    let path = dir.path().join("a.txt");
    let edit = require_success(create_mutation_tools(dir.path())).remove(1);
    let cancel = CancellationToken::new();
    for (before, old, new, expected) in [
        ("héllo 日本 wörld", "日本", "🙂", Ok("héllo 🙂 wörld")),
        ("日本語", "日", "", Ok("本語")),
        ("ab🙂", "🙂", "c", Ok("abc")),
        // Matches are counted without overlap, so "aa" occurs once in "aaa".
        ("aaa", "aa", "b", Ok("ba")),
        ("abc", "x", "y", Err("found 0.")),
        ("x-x", "x", "y", Err("found 2.")),
        ("日x日x日", "日", "y", Err("found 3.")),
    ] {
        require_success(std::fs::write(&path, before));
        let result = edit
            .execute(
                &json!({ "path": "a.txt", "old_string": old, "new_string": new }),
                &cancel,
            )
            .await;
        let after = require_success(std::fs::read_to_string(&path));
        match expected {
            Ok(text) => {
                assert!(!result.is_error, "{before}: {}", result.result);
                assert_eq!(after, text);
            }
            Err(count) => {
                assert!(result.is_error);
                assert_eq!(
                    result.result,
                    format!("edit_file: old_string must occur exactly once; {count}")
                );
                assert_eq!(after, before);
            }
        }
    }
}

#[tokio::test]
async fn multi_edit_applies_replacements_in_order() {
    let dir = require_success(tempdir());
    let path = dir.path().join("a.txt");
    require_success(std::fs::write(&path, "one two"));
    let multi = require_success(create_mutation_tools(dir.path())).remove(2);
    let result = multi
        .execute(
            &json!({ "path": "a.txt", "edits": [
                { "old_string": "one", "new_string": "двa" },
                { "old_string": "двa two", "new_string": "done" }
            ]}),
            &CancellationToken::new(),
        )
        .await;
    assert!(!result.is_error, "{}", result.result);
    assert_eq!(require_success(std::fs::read_to_string(&path)), "done");
}

#[test]
fn built_in_tool_names_match_their_definitions() {
    let dir = require_success(tempdir());
    let mut tools = require_success(create_read_only_tools(dir.path()));
    tools.extend(require_success(create_mutation_tools(dir.path())));
    tools.push(require_success(create_bash_tool(dir.path())));
    tools.push(create_ask_user_tool(std::sync::Arc::new(
        UnavailableQuestioner,
    )));
    for tool in tools {
        assert!(matches!(tool.name(), std::borrow::Cow::Borrowed(_)));
        assert_eq!(tool.name(), tool.definition().name);
    }
}
