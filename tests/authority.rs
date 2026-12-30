//! Reading and writing are separate grants. `fs.read` is read-only; with a read-only workspace
//! grant, which is what a principal holding only `fs.read` gets, every write command is refused
//! by the workspace host and changes nothing.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use dekopon_broker_host::{BrokerHostError, StorageRejection};
use dekopon_fs_provider::{FsProvider, Read, ReadInput, WRITE_LIMIT, Write, WriteInput};
use dekopon_provider_sdk::provider::{
    self, Capabilities, Capability, Code, ImportSet, Needs, Provider,
};
use dekopon_provider_sdk::{CommandRunOutcome, EffectKind, RiskLevel};
use dekopon_provider_sdk_testkit::{
    Harness, HarnessError, Native, NativeOutput, StorageAccess, Workspace, conformance,
};
use serde_json::{Value, json};

fn component() -> PathBuf {
    std::env::var_os("DEKOPON_PROVIDER_COMPONENT")
        .expect("DEKOPON_PROVIDER_COMPONENT must point at a freshly built component")
        .into()
}

fn call(
    workspace: &Workspace,
    access: StorageAccess,
    capability: &str,
    input: &Value,
    stdin: Option<&[u8]>,
) -> NativeOutput {
    let mut native = Native::<FsProvider>::new().workspace(workspace, access);
    if let Some(stdin) = stdin {
        native = native.stdin(stdin.to_vec());
    }
    native.call(capability, &input.to_string())
}

fn cat(workspace: &Workspace, path: &str) -> NativeOutput {
    call(
        workspace,
        StorageAccess::ReadOnly,
        "fs.read",
        &json!({"command": "cat", "path": path}),
        None,
    )
}

#[test]
fn both_capabilities_import_only_the_workspace() {
    assert_eq!(<Read as Capability>::NAME, "read");
    assert_eq!(<Write as Capability>::NAME, "write");
    assert_eq!(
        <<Read as Capability>::Needs as Needs>::IMPORTS,
        ImportSet::WORKSPACE
    );
    assert_eq!(
        <<Write as Capability>::Needs as Needs>::IMPORTS,
        ImportSet::WORKSPACE
    );
    assert_eq!(
        <<FsProvider as Provider>::Capabilities as Capabilities<FsProvider>>::IMPORTS,
        ImportSet::WORKSPACE
    );
}

#[test]
fn the_manifest_lists_a_read_and_a_write_capability_with_closed_inputs() {
    let manifest = provider::manifest::<FsProvider>().expect("typed manifest");
    let snapshot = format!(
        "{}\n",
        serde_json::to_string_pretty(&manifest).expect("manifest JSON")
    );
    assert_eq!(snapshot, include_str!("fixtures/typed-manifest.json"));
    assert_eq!(manifest.id.as_str(), "fs");
    assert_eq!(manifest.command_words, ["fs"]);
    let aliases: Vec<_> = manifest
        .aliases
        .iter()
        .map(|alias| (alias.name.as_str(), alias.word.as_str(), &alias.args[..]))
        .collect();
    let short = ["ls", "stat", "du", "df", "find"].map(str::to_owned);
    assert_eq!(
        aliases,
        [
            ("ls", "fs", &short[0..1]),
            ("stat", "fs", &short[1..2]),
            ("du", "fs", &short[2..3]),
            ("df", "fs", &short[3..4]),
            ("find", "fs", &short[4..5]),
        ]
    );
    let ids: Vec<&str> = manifest
        .capabilities
        .iter()
        .map(|cap| cap.id.as_str())
        .collect();
    assert_eq!(ids, ["fs.read", "fs.write"]);
    assert_eq!(manifest.capabilities[0].effect, EffectKind::ReadOnly);
    assert_eq!(manifest.capabilities[1].effect, EffectKind::LocalWrite);
    for cap in &manifest.capabilities {
        assert_eq!(cap.risk, RiskLevel::Low, "{}", cap.id.as_str());
    }
    for cap in &manifest.capabilities {
        let schema = &cap.input_schema;
        assert_eq!(schema["type"], "object", "{}", cap.id.as_str());
        assert_eq!(schema["additionalProperties"], false, "{}", cap.id.as_str());
        assert_eq!(
            schema["required"],
            json!(["command"]),
            "{}",
            cap.id.as_str()
        );
    }
    assert_eq!(
        manifest.capabilities[0].input_schema["properties"]["command"]["enum"],
        json!(["ls", "cat", "diff", "stat", "du", "df", "find"])
    );
    assert_eq!(
        manifest.capabilities[1].input_schema["properties"]["command"]["enum"],
        json!(["put", "edit", "mkdir", "rm", "mv"])
    );
}

#[test]
fn inputs_that_mix_commands_are_refused_with_every_conflict() {
    let workspace = Workspace::new().unwrap();
    let mixed = call(
        &workspace,
        StorageAccess::ReadWrite,
        "fs.write",
        &json!({"command": "mv", "path": "a", "parents": true, "to": "b"}),
        None,
    );
    assert_eq!(mixed.status, 2, "{}", mixed.stderr);
    let mixed = call(
        &workspace,
        StorageAccess::ReadOnly,
        "fs.read",
        &json!({"command": "cat", "long": true}),
        None,
    );
    assert_eq!(mixed.status, 2, "{}", mixed.stderr);
    // The host shortens the refusal to "invalid value"; the input type names every conflict.
    let write = serde_json::from_value::<WriteInput>(
        json!({"command": "mv", "path": "a", "parents": true, "to": "b"}),
    )
    .unwrap_err();
    assert_eq!(
        write.to_string(),
        "mv does not take parents; mv does not take path; mv needs from"
    );
    let read =
        serde_json::from_value::<ReadInput>(json!({"command": "cat", "long": true})).unwrap_err();
    assert_eq!(read.to_string(), "cat does not take long; cat needs path");
    for (input, said) in [
        (
            json!({"command": "mkdir", "path": "a", "recursive": true, "force": true}),
            "mkdir does not take recursive; mkdir does not take force",
        ),
        (
            json!({"command": "edit", "path": "a", "old": "x"}),
            "edit does not take path; edit needs paths; edit needs new",
        ),
        (
            json!({"command": "edit", "old": "", "new": "x"}),
            "edit needs paths; edit needs text in old",
        ),
        (
            json!({"command": "edit", "paths": ["a"], "old": "x", "new": "x"}),
            "edit needs old and new to differ",
        ),
        (
            json!({"command": "rm", "path": "a", "paths": ["b"], "old": "x", "new": "y", "all": true}),
            "rm does not take paths; rm does not take old; rm does not take new; rm does not take all",
        ),
    ] {
        let refused = serde_json::from_value::<WriteInput>(input.clone()).unwrap_err();
        assert_eq!(refused.to_string(), said);
        let ran = call(
            &workspace,
            StorageAccess::ReadWrite,
            "fs.write",
            &input,
            None,
        );
        assert_eq!(ran.status, 2, "{}", ran.stderr);
    }
    let read = serde_json::from_value::<ReadInput>(json!({"command": "df", "directory": true}));
    assert_eq!(read.unwrap_err().to_string(), "df does not take directory");
    for (input, said) in [
        (
            json!({"command":"find", "path":"a", "long":true, "expression":["or"]}),
            "find does not take long; find does not take path; -o needs an expression on both sides",
        ),
        (
            json!({"command":"df", "paths":["a"], "expression":["print"]}),
            "df does not take paths; df does not take expression",
        ),
        (
            json!({"command": "cat", "path": "a", "human": true}),
            "cat does not take human",
        ),
        (
            json!({"command": "diff", "old": "a", "new": "b", "human": true}),
            "diff does not take human",
        ),
        (
            json!({"command": "stat", "path": "a", "human": true}),
            "stat does not take human",
        ),
        (
            json!({"command": "diff", "path": "a", "old": "-"}),
            "diff does not take path; diff needs new; diff needs a file in old; only new can be -",
        ),
        (
            json!({"command": "cat", "path": "a", "old": "a", "new": "-"}),
            "cat does not take old; cat does not take new",
        ),
    ] {
        let refused = serde_json::from_value::<ReadInput>(input.clone()).unwrap_err();
        assert_eq!(refused.to_string(), said);
        let ran = call(&workspace, StorageAccess::ReadOnly, "fs.read", &input, None);
        assert_eq!(ran.status, 2, "{}", ran.stderr);
    }
}

#[test]
fn several_paths_replace_path_for_ls_and_du_and_are_refused_by_cat_stat_df_and_diff() {
    for (input, message) in [
        (
            json!({"command":"ls", "path":"a", "paths":["b"]}),
            "ls takes either path or paths",
        ),
        (
            json!({"command":"du", "paths":[]}),
            "du needs at least one entry in paths",
        ),
        (
            json!({"command":"cat", "paths":["a"]}),
            "cat does not take paths; cat needs path",
        ),
        (
            json!({"command":"stat", "path":"a", "paths":["b"]}),
            "stat does not take paths",
        ),
        (
            json!({"command":"df", "paths":["a"]}),
            "df does not take paths",
        ),
        (
            json!({"command":"diff", "paths":["a"]}),
            "diff does not take paths; diff needs old; diff needs new",
        ),
    ] {
        let error = serde_json::from_value::<ReadInput>(input).unwrap_err();
        assert_eq!(error.to_string(), message);
    }
}

#[test]
fn several_paths_keep_stdout_on_a_missing_entry_under_fs_read_alone() {
    let workspace = Workspace::new().unwrap();
    for path in ["a", "b"] {
        assert_eq!(typed(&workspace, &["mkdir", path], None).0, 0);
    }
    for (command, stdout) in [
        ("ls", "a:\n\nb:\n"),
        (
            "du",
            "path: a\nbytes: 0\nfiles: 0\ndirectories: 0\npath: b\nbytes: 0\nfiles: 0\ndirectories: 0\n",
        ),
    ] {
        let ran = call(
            &workspace,
            StorageAccess::ReadOnly,
            "fs.read",
            &json!({"command": command, "paths": ["a", "nope", "b"]}),
            None,
        );
        assert_eq!(ran.status, 1, "{}", ran.stderr);
        assert_eq!(ran.stdout, stdout.as_bytes());
        assert_eq!(
            ran.stderr,
            format!("fs {command}: 'nope': not-found: no such file or directory\n")
        );
    }
}

#[test]
fn a_diff_with_piped_text_shows_the_change_under_fs_read_alone_and_saves_nothing() {
    let workspace = Workspace::new().unwrap();
    let saved = typed(&workspace, &["put", "f"], Some(b"a\nkeep\n"));
    assert_eq!(saved.0, 0, "{}", saved.1);
    let CommandRunOutcome::Proposed {
        capability, input, ..
    } = provider::command::<FsProvider>(&["diff", "f", "-"].map(str::to_owned), true)
    else {
        panic!("a proposal")
    };
    let diff = |stdin| {
        call(
            &workspace,
            StorageAccess::ReadOnly,
            capability.as_str(),
            &input,
            Some(stdin),
        )
    };
    let ran = diff(b"b\nkeep\n");
    assert_eq!(
        String::from_utf8(ran.stdout).unwrap(),
        "--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n-a\n+b\n keep\n"
    );
    assert_eq!(ran.stderr, "fs diff: 'f' and stdin differ\n");
    assert_eq!(ran.status, 1);
    let same = diff(b"a\nkeep\n");
    assert_eq!((same.status, same.stderr.as_str()), (0, ""));
    assert!(same.stdout.is_empty());
    assert_eq!(cat(&workspace, "f").stdout, b"a\nkeep\n");
}

#[test]
fn a_read_only_grant_refuses_every_write_command_and_changes_nothing() {
    let workspace = Workspace::new().unwrap();
    let seeded = call(
        &workspace,
        StorageAccess::ReadWrite,
        "fs.write",
        &json!({"command": "put", "path": "keep.txt"}),
        Some(b"kept\n"),
    );
    assert_eq!(seeded.status, 0, "{}", seeded.stderr);
    let mkdir = call(
        &workspace,
        StorageAccess::ReadWrite,
        "fs.write",
        &json!({"command": "mkdir", "path": "dir"}),
        None,
    );
    assert_eq!(mkdir.status, 0, "{}", mkdir.stderr);
    let saved = typed(&workspace, &["put", "dir/file"], Some(b"inside"));
    assert_eq!(saved.0, 0, "{}", saved.1);

    for (input, stdin) in [
        (
            json!({"command": "put", "path": "keep.txt"}),
            Some(&b"over\n"[..]),
        ),
        (json!({"command": "put", "path": "new.txt"}), Some(b"x")),
        (
            json!({"command": "edit", "paths": ["keep.txt"], "old": "kept", "new": "lost"}),
            None,
        ),
        (json!({"command": "mkdir", "path": "other"}), None),
        (
            json!({"command": "mkdir", "path": "a/b", "parents": true}),
            None,
        ),
        (json!({"command": "rm", "path": "keep.txt"}), None),
        (json!({"command": "rm", "path": "dir"}), None),
        (
            json!({"command": "rm", "path": "dir", "recursive": true}),
            None,
        ),
        (
            json!({"command": "mv", "from": "keep.txt", "to": "moved.txt"}),
            None,
        ),
    ] {
        let refused = call(
            &workspace,
            StorageAccess::ReadOnly,
            "fs.write",
            &input,
            stdin,
        );
        assert_eq!(refused.status, 1, "{input}");
        assert!(
            refused.stderr.contains("permission-denied"),
            "{input}: {}",
            refused.stderr
        );
    }

    assert_eq!(cat(&workspace, "keep.txt").stdout, b"kept\n");
    assert_eq!(cat(&workspace, "dir/file").stdout, b"inside");
    let listed = call(
        &workspace,
        StorageAccess::ReadOnly,
        "fs.read",
        &json!({"command": "ls"}),
        None,
    );
    assert_eq!(listed.stdout, b"dir/\nkeep.txt\n", "{}", listed.stderr);
}

#[test]
fn a_put_lands_when_its_invocation_succeeds_and_a_fresh_invocation_reads_it() {
    let workspace = Workspace::new().unwrap();
    let data: Vec<u8> = (0..300 * 1024).map(|index| (index % 253) as u8).collect();
    let put = call(
        &workspace,
        StorageAccess::ReadWrite,
        "fs.write",
        &json!({"command": "put", "path": "data.bin"}),
        Some(&data),
    );
    assert_eq!(put.status, 0, "{}", put.stderr);
    assert!(put.stdout.is_empty());
    assert_eq!(cat(&workspace, "data.bin").stdout, data);
    let df = call(
        &workspace,
        StorageAccess::ReadOnly,
        "fs.read",
        &json!({"command": "df"}),
        None,
    );
    let df = String::from_utf8(df.stdout).unwrap();
    assert!(
        df.starts_with(&format!("used: {} bytes\n", data.len())),
        "{df}"
    );
}

#[test]
fn a_put_may_fill_the_write_budget_its_path_counted_and_one_byte_more_is_refused_in_words() {
    let workspace = Workspace::new().unwrap();
    let path = "full.bin";
    let put = |length: usize| {
        call(
            &workspace,
            StorageAccess::ReadWrite,
            "fs.write",
            &json!({"command": "put", "path": path}),
            Some(&vec![b'z'; length]),
        )
    };
    let most = usize::try_from(WRITE_LIMIT).unwrap() - path.len();
    let full = put(most);
    assert_eq!(full.status, 0, "{}", full.stderr);
    let over = put(most + 1);
    assert_eq!(over.status, 1, "{}", over.stderr);
    assert!(
        over.stderr.contains(
            "fs put: 'full.bin': stdin and the path are together longer than the 16777216 bytes (16 MiB) one fs put may write; nothing was written"
        ),
        "{}",
        over.stderr
    );
    assert_eq!(cat(&workspace, path).stdout.len(), most);
}

/// Runs a command line as the broker does: the proposal it makes, then the capability it names.
fn typed(workspace: &Workspace, words: &[&str], stdin: Option<&[u8]>) -> (u8, String) {
    let argv: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    match provider::command::<FsProvider>(&argv, stdin.is_some()) {
        CommandRunOutcome::Proposed {
            capability, input, ..
        } => {
            let ran = call(
                workspace,
                StorageAccess::ReadWrite,
                capability.as_str(),
                &input,
                stdin,
            );
            (ran.status, ran.stderr)
        }
        CommandRunOutcome::Rendered { status, stderr, .. } => (status, stderr),
        CommandRunOutcome::Failed { error } => {
            assert_eq!(error.code, Code::USAGE.as_str(), "{words:?}");
            (Code::USAGE.status().get(), error.message)
        }
    }
}

#[test]
fn an_edit_lands_in_every_file_or_in_none() {
    let workspace = Workspace::new().unwrap();
    for (path, bytes) in [("a", "old a\n"), ("b", "old b\n"), ("c", "other\n")] {
        let put = typed(&workspace, &["put", path], Some(bytes.as_bytes()));
        assert_eq!(put.0, 0, "{}", put.1);
    }
    let edit = |paths: &[&str]| {
        let input = json!({"command": "edit", "paths": paths, "old": "old", "new": "new"});
        call(
            &workspace,
            StorageAccess::ReadWrite,
            "fs.write",
            &input,
            None,
        )
    };
    let holds = |a: &str, b: &str| {
        assert_eq!(cat(&workspace, "a").stdout, a.as_bytes());
        assert_eq!(cat(&workspace, "b").stdout, b.as_bytes());
    };
    let refused = edit(&["a", "b", "c"]);
    assert_eq!(refused.status, 1);
    assert_eq!(
        refused.stderr,
        "fs edit: 'c': --old was not found; nothing was written\n"
    );
    assert!(refused.stdout.is_empty());
    holds("old a\n", "old b\n");
    // Named twice, `a` is not the file the second commit expects once the first is applied: the
    // host refuses the call after the lines are printed, as it does when another writer was there.
    let refused = edit(&["b", "a", "./a"]);
    assert_eq!(refused.status, 1);
    assert!(refused.stdout.starts_with(b"b: replaced 1, at line 1\n"));
    assert!(
        refused.stderr.contains("/a") && refused.stderr.contains("changed"),
        "{}",
        refused.stderr
    );
    holds("old a\n", "old b\n");
    let edited = edit(&["a", "b"]);
    assert_eq!(edited.status, 0, "{}", edited.stderr);
    assert_eq!(
        edited.stdout,
        b"a: replaced 1, at line 1\nb: replaced 1, at line 1\n"
    );
    holds("new a\n", "new b\n");
}

#[test]
fn a_dot_dot_command_line_exits_2_and_leaves_every_file() {
    let workspace = Workspace::new().unwrap();
    for words in [["mkdir", "folder"], ["mkdir", "notes"]] {
        assert_eq!(typed(&workspace, &words, None).0, 0, "{words:?}");
    }
    let files: [(&str, &[u8]); 7] = [
        ("archive", b"archive\n"),
        ("folder/a", b"folder a\n"),
        ("a", b"root a\n"),
        ("b", b"root b\n"),
        ("c", b"root c\n"),
        ("d", b"root d\n"),
        ("notes/x", b"x\n"),
    ];
    for (path, bytes) in files {
        assert_eq!(
            typed(&workspace, &["put", path], Some(bytes)).0,
            0,
            "{path}"
        );
    }
    let listing = |path: &str| typed(&workspace, &["ls", "-l", path], None);
    let before = (listing("/"), listing("folder"), listing("notes"));

    for (words, stdin, path) in [
        (&["mv", "folder/a", "archive/.."][..], None, "archive/.."),
        (&["mv", "archive/../d", "e"], None, "archive/../d"),
        (&["rm", "archive/../b"], None, "archive/../b"),
        (
            &["edit", "a", "archive/../b", "--old", "root", "--new", "top"],
            None,
            "archive/../b",
        ),
        (
            &["put", "archive/../c"],
            Some(&b"new c\n"[..]),
            "archive/../c",
        ),
        (&["cat", "./notes/../notes/x"], None, "./notes/../notes/x"),
    ] {
        let (status, stderr) = typed(&workspace, words, stdin);
        assert_eq!(status, 2, "{words:?}: {stderr}");
        assert!(stderr.contains(&format!("'{path}'")), "{words:?}: {stderr}");
    }

    for (path, bytes) in files {
        assert_eq!(cat(&workspace, path).stdout, bytes, "{path}");
    }
    assert!(cat(&workspace, "e").status != 0);
    assert_eq!((listing("/"), listing("folder"), listing("notes")), before);
}

#[test]
fn the_component_conforms() {
    conformance::<FsProvider>(&component()).expect("conformance");
}

#[test]
fn neither_capability_runs_without_a_storage_grant() {
    for (capability, input) in [
        ("fs.read", json!({"command": "df"})),
        ("fs.write", json!({"command": "mkdir", "path": "x"})),
    ] {
        let denied = Harness::<FsProvider>::get(component()).call(capability, input);
        let Err(HarnessError::Invocation(failure)) = denied else {
            panic!("{capability} without a grant must be a host refusal")
        };
        assert!(
            matches!(
                *failure.error,
                BrokerHostError::StorageCallRejected {
                    reason: StorageRejection::Disabled,
                    ..
                }
            ),
            "{capability}: {}",
            failure.error
        );
    }
}

#[test]
fn find_keeps_stdout_and_reports_missing_starts_under_read_only_access() {
    let workspace = Workspace::new().unwrap();
    assert_eq!(typed(&workspace, &["put", "file.md"], Some(b"kept")).0, 0);
    let ran = call(
        &workspace,
        StorageAccess::ReadOnly,
        "fs.read",
        &json!({"command":"find", "paths":["./missing", "."], "expression":["file", {"name":"*.md"}]}),
        None,
    );
    assert_eq!(ran.status, 1);
    assert_eq!(
        ran.stderr,
        "fs find: './missing': not-found: no such file or directory\n"
    );
    assert_eq!(ran.stdout, b"./file.md\n");
    for words in [
        &["find", ".", "-delete"][..],
        &["find", ".", "-exec", "rm", "{}", "+"],
    ] {
        assert_eq!(typed(&workspace, words, None).0, 2);
        assert_eq!(cat(&workspace, "file.md").stdout, b"kept");
    }
}
