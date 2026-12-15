//! Reading and writing are separate grants. `fs.read` is read-only; with a read-only workspace
//! grant, which is what a principal holding only `fs.read` gets, every write command is refused
//! by the workspace host and changes nothing.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use dekopon_broker_host::{BrokerHostError, StorageRejection};
use dekopon_fs_provider::{FsProvider, Read, ReadInput, Write, WriteInput};
use dekopon_provider_sdk::provider::{self, Capabilities, Capability, ImportSet, Needs, Provider};
use dekopon_provider_sdk::{EffectKind, RiskLevel};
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
        json!(["ls", "cat", "stat", "du", "df"])
    );
    assert_eq!(
        manifest.capabilities[1].input_schema["properties"]["command"]["enum"],
        json!(["put", "mkdir", "rm", "mv"])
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

    for (input, stdin) in [
        (
            json!({"command": "put", "path": "keep.txt"}),
            Some(&b"over\n"[..]),
        ),
        (json!({"command": "put", "path": "new.txt"}), Some(b"x")),
        (json!({"command": "mkdir", "path": "other"}), None),
        (
            json!({"command": "mkdir", "path": "a/b", "parents": true}),
            None,
        ),
        (json!({"command": "rm", "path": "keep.txt"}), None),
        (json!({"command": "rm", "path": "dir"}), None),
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
