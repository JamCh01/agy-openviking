//! Which archive of a release `scripts/fetch-binary.sh` asks for on which machine. The machines
//! are made up: `uname`, `sysctl` and `curl` are small scripts in front of the real ones.
#![cfg(unix)]

use super::*;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;

const VERSION: &str = "9.8.7";

struct Machine {
    os: &'static str,
    arch: &'static str,
    /// What `sysctl -n hw.optional.arm64` prints; it fails where it does not know the name.
    arm64: Option<&'static str>,
}

struct Fetch {
    /// The URLs it asked for.
    asked: Vec<String>,
    exit_code: i32,
    stderr: String,
}

fn repo(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// Runs the script on a machine. The download always fails, after its URL was noted.
fn fetch(machine: &Machine) -> Fetch {
    let temp = TempDir::new().unwrap();
    let tools = temp.path().join("tools");
    fs::create_dir(&tools).unwrap();
    let asked = temp.path().join("asked");
    let sysctl = machine.arm64.map_or_else(
        || "echo \"sysctl: unknown oid\" >&2; exit 1".to_string(),
        |value| format!("[ \"$*\" = '-n hw.optional.arm64' ] && echo {value}"),
    );
    let (os, arch) = (machine.os, machine.arch);
    for (name, body) in [
        (
            "uname",
            format!("case \"$1\" in -s) echo {os} ;; -m) echo {arch} ;; esac"),
        ),
        ("sysctl", sysctl),
        (
            "curl",
            format!(
                "for a; do case $a in http*) echo \"$a\" >>'{}' ;; esac; done; exit 22",
                asked.display()
            ),
        ),
    ] {
        let file = tools.join(name);
        fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", tools.display(), std::env::var("PATH").unwrap());
    let output = Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fetch-binary.sh"))
        .arg(VERSION)
        .arg(temp.path().join("bin/ov-agy"))
        .env("PATH", path)
        .env("PLUGIN_ROOT", "/plugins/openviking")
        .env("OPENVIKING_RELEASE_BASE_URL", "http://releases.example")
        .output()
        .unwrap();
    assert!(
        output.stdout.is_empty(),
        "stdout belongs to agy: {output:?}"
    );
    let asked = fs::read_to_string(asked).unwrap_or_default();
    Fetch {
        asked: asked.lines().map(str::to_string).collect(),
        exit_code: output.status.code().unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

const SUPPORTED: [(Machine, &str, &str); 6] = [
    (
        Machine {
            os: "Darwin",
            arch: "arm64",
            arm64: Some("1"),
        },
        "aarch64-apple-darwin",
        "tar.gz",
    ),
    // A terminal that runs under Rosetta.
    (
        Machine {
            os: "Darwin",
            arch: "x86_64",
            arm64: Some("1"),
        },
        "aarch64-apple-darwin",
        "tar.gz",
    ),
    (
        Machine {
            os: "Linux",
            arch: "x86_64",
            arm64: None,
        },
        "x86_64-unknown-linux-musl",
        "tar.gz",
    ),
    (
        Machine {
            os: "Linux",
            arch: "aarch64",
            arm64: None,
        },
        "aarch64-unknown-linux-musl",
        "tar.gz",
    ),
    (
        Machine {
            os: "MINGW64_NT-10.0",
            arch: "x86_64",
            arm64: None,
        },
        "x86_64-pc-windows-msvc",
        "zip",
    ),
    (
        Machine {
            os: "MSYS_NT-10.0",
            arch: "x86_64",
            arm64: None,
        },
        "x86_64-pc-windows-msvc",
        "zip",
    ),
];

#[test]
fn every_machine_gets_the_archive_of_its_platform() {
    for (machine, target, kind) in SUPPORTED {
        let fetch = fetch(&machine);
        let archive = format!("http://releases.example/ov-agy-v{VERSION}-{target}.{kind}");
        assert_eq!(fetch.asked, [archive], "{}", fetch.stderr);
        // The failed download is what ends it.
        assert_eq!(fetch.exit_code, 22, "{}", fetch.stderr);
    }
}

/// There is nothing to download for it, so the user learns at once what to do instead.
#[test]
fn an_intel_mac_is_told_how_to_build_the_binary() {
    for arm64 in [None, Some("0")] {
        let fetch = fetch(&Machine {
            os: "Darwin",
            arch: "x86_64",
            arm64,
        });
        assert_eq!(fetch.asked, Vec::<String>::new());
        assert_eq!(fetch.exit_code, 1, "{}", fetch.stderr);
        let told = "[ov-agy] There is no prebuilt binary for Intel Macs. Build one, which takes \
                    Rust (https://rustup.rs):\n\
                    [ov-agy]   cd \"/plugins/openviking\" && cargo build --release\n";
        assert_eq!(fetch.stderr, told);
    }
}

/// The names in a text that look like a target of Rust.
fn targets(text: &str) -> BTreeSet<&str> {
    let words = text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')));
    words
        .filter(|word| word.starts_with("x86_64-") || word.starts_with("aarch64-"))
        .collect()
}

#[test]
fn a_release_has_the_archives_that_the_script_and_the_readmes_name() {
    let asked: BTreeSet<&str> = SUPPORTED.iter().map(|(_, target, _)| *target).collect();
    for file in [
        ".github/workflows/release.yml",
        "scripts/fetch-binary.sh",
        "README.md",
        "README.zh-CN.md",
        "README.zh-TW.md",
        "README.ja.md",
    ] {
        assert_eq!(targets(&repo(file)), asked, "{file}");
    }
}
