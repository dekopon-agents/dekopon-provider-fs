//! The command line the agent types, as the broker proposes it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use dekopon_fs_provider::FsProvider;
use dekopon_provider_sdk::{CommandRunOutcome, provider};
use serde_json::{Value, json};

fn propose(words: &[&str], piped: bool) -> CommandRunOutcome {
    let argv: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    provider::command::<FsProvider>(&argv, piped)
}

fn proposed(words: &[&str], piped: bool) -> (String, Value) {
    match propose(words, piped) {
        CommandRunOutcome::Proposed {
            capability,
            input,
            secret_use,
        } => {
            assert!(secret_use.is_none());
            (capability.as_str().to_owned(), input)
        }
        other => panic!("{words:?}: {other:?}"),
    }
}

fn read(words: &[&str]) -> Value {
    let (capability, input) = proposed(words, false);
    assert_eq!(capability, "fs.read", "{words:?}");
    input
}

fn write(words: &[&str]) -> Value {
    let (capability, input) = proposed(words, true);
    assert_eq!(capability, "fs.write", "{words:?}");
    input
}

fn usage(words: &[&str], piped: bool) -> String {
    match propose(words, piped) {
        CommandRunOutcome::Failed { error } => {
            assert_eq!(error.code, "usage");
            error.message
        }
        CommandRunOutcome::Rendered { status, stderr, .. } => {
            assert_eq!(status, 2, "{words:?}");
            stderr
        }
        other => panic!("{words:?}: {other:?}"),
    }
}

fn help(words: &[&str]) -> String {
    match propose(words, false) {
        CommandRunOutcome::Rendered { status, stdout, .. } => {
            assert_eq!(status, 0);
            stdout
        }
        other => panic!("{words:?}: {other:?}"),
    }
}

#[test]
fn read_commands_propose_fs_read() {
    assert_eq!(read(&["ls"]), json!({"command": "ls"}));
    assert_eq!(
        read(&["ls", "-l", "scripts"]),
        json!({"command": "ls", "path": "scripts", "long": true})
    );
    for (words, same) in [
        (&["ls", "-la", "x"][..], &["ls", "-l", "x"][..]),
        (&["ls", "-lA", "x"], &["ls", "-l", "x"]),
        (&["ls", "-a"], &["ls"]),
        (&["ls", "--all"], &["ls"]),
        (&["ls", "--almost-all", "x"], &["ls", "x"]),
        (&["ls", "--directory", "x"], &["ls", "-d", "x"]),
    ] {
        assert_eq!(read(words), read(same), "{words:?}");
    }
    assert_eq!(
        read(&["ls", "-lh", "x"]),
        json!({"command": "ls", "path": "x", "long": true, "human": true})
    );
    assert_eq!(
        read(&["du", "-sh", "x"]),
        json!({"command": "du", "path": "x", "human": true})
    );
    assert_eq!(read(&["du", "-s"]), read(&["du"]));
    assert_eq!(read(&["df", "-h"]), json!({"command": "df", "human": true}));
    assert_eq!(
        read(&["ls", "-ld", "x"]),
        json!({"command": "ls", "path": "x", "long": true, "directory": true})
    );
    assert_eq!(
        read(&["cat", "pr.diff"]),
        json!({"command": "cat", "path": "pr.diff"})
    );
    assert_eq!(
        read(&["cat", "pr.diff", "--lines", "120:180"]),
        json!({"command": "cat", "path": "pr.diff", "slice": {"by": "lines", "from": 120, "to": 180}})
    );
    assert_eq!(
        read(&["cat", "pr.diff", "--lines", "120:"])["slice"],
        json!({"by": "lines", "from": 120})
    );
    assert_eq!(
        read(&["cat", "pr.diff", "--offset", "10", "--limit", "5"])["slice"],
        json!({"by": "bytes", "offset": 10, "limit": 5})
    );
    assert_eq!(
        read(&["cat", "pr.diff", "--limit", "5"])["slice"],
        json!({"by": "bytes", "offset": 0, "limit": 5})
    );
    assert_eq!(
        read(&["diff", "a", "b"]),
        json!({"command": "diff", "old": "a", "new": "b"})
    );
    assert_eq!(
        proposed(&["diff", "./-", "-"], true),
        (
            "fs.read".to_owned(),
            json!({"command": "diff", "old": "./-", "new": "-"})
        )
    );
    assert_eq!(
        read(&["stat", "pr.diff"]),
        json!({"command": "stat", "path": "pr.diff"})
    );
    assert_eq!(read(&["du"]), json!({"command": "du"}));
    assert_eq!(
        read(&["du", "scripts"]),
        json!({"command": "du", "path": "scripts"})
    );
    assert_eq!(read(&["df"]), json!({"command": "df"}));
    // A read with stdin piped is still a read.
    assert_eq!(proposed(&["df"], true).0, "fs.read");
}

#[test]
fn several_paths_propose_the_same_read_through_each_alias() {
    let aliases = <FsProvider as provider::Provider>::ALIASES;
    for command in ["ls", "du"] {
        let alias = aliases.iter().find(|alias| alias.name == command).unwrap();
        assert_eq!(alias.word, "fs");
        let mut expanded = alias.args.to_vec();
        expanded.extend(["a", "b"]);
        let explicit = read(&[command, "a", "b"]);
        assert_eq!(read(&expanded), explicit);
        assert_eq!(explicit, json!({"command": command, "paths": ["a", "b"]}));
    }
}

#[test]
fn several_paths_are_documented_and_checked_together() {
    for command in ["ls", "du"] {
        let page = help(&[command, "--help"]);
        assert!(page.contains("PATH..."), "{page}");
        assert!(page.contains("4,096"), "{page}");
        assert_eq!(
            usage(&[command, "a", "../b", "c/.."], false),
            "fs: '../b' and 'c/..' have a .. component, which fs refuses"
        );
    }
}

#[test]
fn write_commands_propose_fs_write() {
    assert_eq!(
        write(&["put", "pr.diff"]),
        json!({"command": "put", "path": "pr.diff"})
    );
    assert_eq!(
        write(&["mkdir", "-p", "a/b"]),
        json!({"command": "mkdir", "path": "a/b", "parents": true})
    );
    assert_eq!(
        write(&["mkdir", "a"]),
        json!({"command": "mkdir", "path": "a"})
    );
    assert_eq!(
        write(&["rm", "pr.diff"]),
        json!({"command": "rm", "path": "pr.diff"})
    );
    assert_eq!(
        write(&["mv", "a", "b"]),
        json!({"command": "mv", "from": "a", "to": "b"})
    );
}

#[test]
fn rm_flags_propose_the_same_recursive_removal() {
    for words in [
        &["rm", "-rf", "a"][..],
        &["rm", "-r", "-f", "a"],
        &["rm", "-Rf", "a"],
        &["rm", "--recursive", "--force", "a"],
    ] {
        assert_eq!(
            write(words),
            json!({"command": "rm", "path": "a", "recursive": true, "force": true})
        );
    }
    assert_eq!(
        write(&["rm", "-f", "a"]),
        json!({"command": "rm", "path": "a", "force": true})
    );
    assert_eq!(
        write(&["rm", "-R", "a"]),
        json!({"command": "rm", "path": "a", "recursive": true})
    );
}

#[test]
fn edit_proposes_the_texts_as_typed() {
    assert_eq!(
        write(&["edit", "a.rs", "b.rs", "--old", "x", "--new", "y"]),
        json!({"command": "edit", "paths": ["a.rs", "b.rs"], "old": "x", "new": "y"})
    );
    // Without a pipe, options first, empty new text, and text that starts with a dash.
    assert_eq!(
        proposed(
            &["edit", "--all", "--old", "- item\n", "--new", "", "list.md"],
            false
        ),
        (
            "fs.write".to_owned(),
            json!({"command": "edit", "paths": ["list.md"], "old": "- item\n", "new": "", "all": true})
        )
    );
    assert_eq!(
        write(&["edit", "f", "--old", "--new", "--new", "--all"]),
        json!({"command": "edit", "paths": ["f"], "old": "--new", "new": "--all"})
    );
}

#[test]
fn usage_errors_name_what_is_wrong() {
    assert!(usage(&["put", "pr.diff"], false).contains("piped stdin"));
    assert!(usage(&["cat", "../x"], false).contains("'../x' has a .. component"));
    assert!(usage(&["mv", "a", "b/../../c"], false).contains("'b/../../c' has a .. component"));
    assert!(
        usage(&["mv", "../a", "../b"], false)
            .contains("'../a' and '../b' have a .. component, which fs refuses")
    );
    for bad in ["0:5", "5", "a:b", "3:0", ":4"] {
        assert!(
            usage(&["cat", "f", "--lines", bad], false).contains("A:B"),
            "{bad}"
        );
    }
    assert!(usage(&["cat", "f", "--lines", "1:2", "--offset", "3"], false).contains("--offset"));
    assert_eq!(
        usage(&["edit", "f", "--old", "", "--new", "x"], false),
        "fs edit: --old is empty; give the text to replace; nothing was written"
    );
    assert_eq!(
        usage(&["edit", "f", "--old", "x", "--new", "x"], false),
        "fs edit: --old and --new are the same; nothing was written"
    );
    assert_eq!(
        usage(
            &["edit", "../a", "b", "c/..", "--old", "x", "--new", "y"],
            false
        ),
        "fs: '../a' and 'c/..' have a .. component, which fs refuses"
    );
    assert!(usage(&["edit", "f", "--old", "x"], false).contains("--new"));
    assert!(usage(&["edit", "--old", "x", "--new", "y"], false).contains("FILE"));
    assert_eq!(
        usage(&["diff", "f", "-"], false),
        "fs diff compares with piped text when NEW is -: `cmd | fs diff f -`"
    );
    assert_eq!(
        usage(&["diff", "-", "f"], true),
        "fs diff: only NEW can be -, the piped text: `cmd | fs diff f -`; a file called - is ./-"
    );
    assert!(usage(&["diff", "-", "-"], true).contains("`cmd | fs diff FILE -`"));
    assert_eq!(
        usage(&["diff", "../a", "b/.."], false),
        "fs: '../a' and 'b/..' have a .. component, which fs refuses"
    );
    assert!(usage(&["diff", "f"], false).contains("<NEW>"));
    assert!(usage(&["ls", "-R"], false).contains("-R"));
    assert!(usage(&["chmod", "f"], false).contains("chmod"));
    assert!(usage(&["rm", "-r", "dir", "other"], false).contains("other"));
}

#[test]
fn help_says_what_each_command_does_and_its_limits() {
    let top = help(&["--help"]);
    for word in [
        "ls", "cat", "diff", "stat", "du", "df", "find", "put", "edit", "mkdir", "rm", "mv",
    ] {
        assert!(top.contains(word), "{word}: {top}");
    }
    assert!(top.contains("fs.read") && top.contains("fs.write"), "{top}");
    assert!(top.contains("16 MiB"), "{top}");
    assert!(
        top.contains("gh pr diff 42 -R OWNER/REPO | fs put pr.diff"),
        "{top}"
    );
    assert!(
        top.contains(
            "fs edit src/config.rs --old 'LIMIT: usize = 1024;' --new 'LIMIT: usize = 2048;'"
        ),
        "{top}"
    );
    assert!(
        top.contains("ls, stat, du, df and find also work without the fs prefix: ls -l scripts is fs ls -l scripts."),
        "{top}"
    );
    assert!(
        top.contains("sed s/a/b/ notes.md | fs diff notes.md -"),
        "{top}"
    );
    assert!(
        top.contains("ls, cat, diff, stat, du, df and find need fs.read"),
        "{top}"
    );
    let find = help(&["find", "--help"]);
    for part in [
        "find . -type f -name '*.md'",
        "4,096",
        "-maxdepth",
        "-path",
        "-o",
        "-print",
    ] {
        assert!(find.contains(part), "{part}: {find}");
    }
    let diff = help(&["diff", "--help"]);
    for sentence in [
        "sed s/a/b/ F | fs diff F - shows a change without saving it",
        "0 when they are the same, and nothing is printed; 1 when they differ; 2 on trouble",
        "fs diff A B || [ $? -eq 1 ] goes on",
        "16 MiB",
    ] {
        assert!(diff.contains(sentence), "{sentence}: {diff}");
    }
    assert!(help(&["cat", "--help"]).contains("16 MiB"));
    assert!(help(&["cat", "--help"]).contains("sed -n"));
    let put = help(&["put", "--help"]);
    for sentence in [
        "The new file replaces the old one all at once, when fs put itself succeeds.",
        "As in Bash, a pipe whose earlier command failed still writes what arrived.",
        "To keep the old file when a command fails or prints nothing",
        "out=$(cmd) && [ -n \"$out\" ] && printf '%s\\n' \"$out\" | fs put PATH",
    ] {
        assert!(put.contains(sentence), "{sentence}: {put}");
    }
    assert!(!put.contains("old file is kept"), "{put}");
    assert!(put.contains("16 MiB"), "{put}");
    let edit = help(&["edit", "--help"]);
    for sentence in [
        "--old must be in each FILE exactly once, and places that overlap count as two",
        "--old \"$(cat <<'OLD'\nfn a() {\n    old();\nOLD\n)\" --new \"$(cat <<'NEW'\n",
        "$( ) drops the last newline",
        "fs edit a.rs --old 'use std::fs;\n' --new ''",
        "16 MiB",
    ] {
        assert!(edit.contains(sentence), "{sentence}: {edit}");
    }
    // A usage error shows the help whole.
    let short = usage(&["edit", "f"], false);
    assert!(!short.contains("truncated"), "{short}");
    let rm = help(&["rm", "--help"]);
    for text in [
        "empty directory",
        "fs rm -rf repo",
        "-R",
        "--recursive",
        "--force",
        "4,096",
        "16 MiB",
    ] {
        assert!(rm.contains(text), "{text}: {rm}");
    }
    assert!(help(&["mv", "--help"]).contains("replaced"));
    assert!(help(&["du", "--help"]).contains("4,096"));
    assert!(help(&["df", "--help"]).contains("headroom"));
    let ls = help(&["ls", "--help"]);
    for flag in ["-l", "-d, --directory", "-a, --all", "-A, --almost-all"] {
        assert!(ls.contains(flag), "{flag}: {ls}");
    }
    for command in ["ls", "du", "df"] {
        let page = help(&[command, "--help"]);
        for text in ["  -h\n", "1.4M or 312K", "      --help\n"] {
            assert!(page.contains(text), "{text}: {page}");
        }
    }
    assert!(help(&["du", "--help"]).contains("  -s\n"));
    for command in [
        "cat", "diff", "stat", "find", "put", "edit", "mkdir", "rm", "mv",
    ] {
        let page = help(&[command, "-h"]);
        assert!(page.contains("  -h, --help"), "{page}");
        assert!(help(&[command, "--help"]).contains("  -h, --help"));
    }
    assert!(help(&["mkdir", "--help"]).contains("-p"));
    assert!(help(&["stat", "--help"]).contains("modification time"));
}

#[test]
fn a_dot_dot_component_anywhere_is_a_usage_error_naming_the_path() {
    for (words, piped, path) in [
        (&["mv", "folder/a", "archive/.."][..], false, "archive/.."),
        (&["mv", "archive/../d", "e"], false, "archive/../d"),
        (&["rm", "archive/../b"], false, "archive/../b"),
        (&["rm", "-rf", "archive/../b"], false, "archive/../b"),
        (&["put", "archive/../c"], true, "archive/../c"),
        (&["cat", "./notes/../notes/x"], false, "./notes/../notes/x"),
        (&["ls", ".."], false, ".."),
    ] {
        let said = usage(words, piped);
        assert!(
            said.contains(&format!("'{path}' has a .. component")),
            "{words:?}: {said}"
        );
    }
    // `.`, a leading `./` and a trailing `/` or `/.` are still taken as typed.
    assert_eq!(
        read(&["cat", "./notes/./x"]),
        json!({"command": "cat", "path": "./notes/./x"})
    );
    assert_eq!(
        write(&["mv", "./a", "archive/."]),
        json!({"command": "mv", "from": "./a", "to": "archive/."})
    );
    assert_eq!(read(&["ls", "."]), json!({"command": "ls", "path": "."}));
}

#[test]
fn find_and_fs_find_make_the_same_read_proposal() {
    use dekopon_provider_sdk::provider::Provider;

    let alias = FsProvider::ALIASES
        .iter()
        .find(|alias| alias.name == "find")
        .unwrap();
    assert_eq!(alias.word, "fs");
    let args = [
        "a",
        "b",
        "-maxdepth",
        "1",
        "-type",
        "f",
        "-name",
        "*.md",
        "-o",
        "-path",
        "*x*",
        "-print",
    ];
    let short = read(&[alias.args, &args].concat());
    let prefixed = read(&[&["find"][..], &args].concat());
    assert_eq!(short, prefixed);
    assert_eq!(
        short,
        json!({
            "command": "find", "paths": ["a", "b"],
            "expression": [{"max-depth": 1}, "file", {"name": "*.md"}, "or", {"path": "*x*"}, "print"]
        })
    );
    assert_eq!(read(&["find"]), json!({"command": "find"}));
    assert_eq!(
        read(&["find", "-type", "d"]),
        json!({"command": "find", "expression": ["directory"]})
    );
    assert_eq!(
        usage(&["find", "../a", "b/..", "-print"], false),
        "fs: '../a' and 'b/..' have a .. component, which fs refuses"
    );
}
