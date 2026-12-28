//! Isolation: the container sees and reaches only what's shared with it, and can't leave code
//! behind that Windows would run without a warning. Checked on the request MXC is given.

use super::{addresses, scratch, write};
use crate::config::HostConfig;
use crate::devcontainer::Messages;
use crate::paths::{self, Access};
use crate::sandbox::Run;
use crate::{shim, supported, Sandbox};
use mxc_sdk::v1::{ContainerRequest, NetworkAction, NetworkPortPolicy, NetworkProtocol};
use std::collections::BTreeMap;
use std::fs::File;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use Access::{ReadOnly, ReadWrite};

fn request(sandbox: &Sandbox) -> (ContainerRequest, Run) {
    sandbox.build_request("true", &[]).unwrap()
}

/// The host paths the container gets, besides agent-dev-container's own shim.
fn shares(request: &ContainerRequest) -> BTreeMap<PathBuf, Access> {
    let shim = paths::host_path(&shim::dir()).unwrap();
    let files = request.filesystem.as_ref().unwrap();
    let readwrite = files.readwrite_paths.iter().map(|path| (path, ReadWrite));
    let readonly = files.readonly_paths.iter().map(|path| (path, ReadOnly));
    readwrite.chain(readonly).filter(|(path, _)| **path != shim).map(|(path, access)| (path.into(), access)).collect()
}

#[test]
fn the_container_gets_only_what_is_shared() {
    let root = PathBuf::from(paths::host_path(&scratch("shares")).unwrap());
    for file in [r"app\.git\HEAD", r"app\nested\.git", r"app\docs\a.md", r"notes\.git\HEAD", "secret.txt"] {
        write(root.join(file), "");
    }
    for file in [r"bare\HEAD", r"bare\objects\a", r"bare\refs\a", r"trees\HEAD", r"trees\objects\a", r"trees\refs\a"] {
        write(root.join("repos").join(file), "");
    }
    write(root.join(r"repos\trees\main\.git"), "");
    // What git keeps in a bare repository for a work tree elsewhere.
    write(root.join(r"repos\bare\worktrees\a\HEAD"), "");
    write(root.join(r"repos\bare\worktrees\a\commondir"), "");
    type Share = fn(Sandbox, &Path) -> Sandbox;
    type Row = (&'static str, Share, &'static [(&'static str, Access)]);
    let rows: [Row; 6] = [
        ("nothing by default", |sandbox, _| sandbox, &[]),
        (
            "the working directory, but no .git folder or file in it is writable",
            |sandbox, root| sandbox.working_dir(root.join("app")),
            &[("app", ReadWrite), (r"app\.git", ReadOnly), (r"app\nested\.git", ReadOnly)],
        ),
        (
            "nor in another shared folder",
            |sandbox, root| sandbox.share(root.join("notes"), ReadWrite),
            &[("notes", ReadWrite), (r"notes\.git", ReadOnly)],
        ),
        (
            "nor is a bare repository, unless it has work trees in it",
            |sandbox, root| sandbox.share(root.join("repos"), ReadWrite),
            &[("repos", ReadWrite), (r"repos\bare", ReadOnly), (r"repos\trees\main\.git", ReadOnly)],
        ),
        (
            "a folder shared read-only is",
            |sandbox, root| sandbox.share(root.join("notes"), ReadOnly),
            &[("notes", ReadOnly)],
        ),
        (
            "also inside a writable one",
            |sandbox, root| sandbox.share(root.join("notes"), ReadWrite).share(root.join(r"notes\.git"), ReadOnly),
            &[("notes", ReadWrite), (r"notes\.git", ReadOnly)],
        ),
    ];
    for (rule, share, expected) in rows {
        let (request, _run) = request(&share(Sandbox::new("image"), &root));
        let expected = expected.iter().map(|(path, access)| (root.join(path), *access)).collect();
        assert_eq!(shares(&request), expected, "{rule}");
    }
}

/// What an agent on Windows runs or follows is read-only; what it saves as it runs isn't.
#[test]
fn agents_can_write_their_data_but_not_their_settings() {
    let rows = [
        ("claude", r".claude\settings.json", ReadOnly),
        ("claude", r".claude\plugins\a\plugin.json", ReadOnly),
        ("claude", r".claude\state\hooks-consent.json", ReadOnly),
        ("claude", r".claude\something-new.json", ReadOnly),
        ("claude", r".claude\.credentials.json", ReadWrite),
        ("claude", r".claude\projects\a.jsonl", ReadWrite),
        ("claude", r".claude\.update.lock", ReadWrite),
        ("copilot", r".copilot\mcp-config.json", ReadOnly),
        ("copilot", r".copilot\hooks\a.json", ReadOnly),
        ("copilot", r".copilot\session-state\a.json", ReadWrite),
        ("devin", r"AppData\Roaming\devin\mcp_config.json", ReadOnly),
        ("devin", r"AppData\Roaming\devin\cli\plugins\a.json", ReadOnly),
        ("devin", r"AppData\Roaming\devin\cli\sessions\a.json", ReadWrite),
    ];
    scratch("agents");
    let profile = PathBuf::from(paths::host_path(Path::new(&std::env::var_os("USERPROFILE").unwrap())).unwrap());
    for (_, file, _) in rows {
        write(profile.join(file), "{}");
    }
    for agent in supported::ALL {
        let (request, _run) = request(&(agent.share_config)(Sandbox::new("image")));
        let shares = shares(&request);
        for (_, file, expected) in rows.iter().filter(|(name, ..)| *name == agent.name) {
            let access = profile.join(file).ancestors().find_map(|path| shares.get(path).copied());
            assert_eq!(access, Some(*expected), "{file}");
        }
        assert!(rows.iter().any(|(name, ..)| *name == agent.name), "{} has no rows", agent.name);
    }
}

#[test]
fn only_allowed_public_addresses_can_be_reached() {
    scratch("network");
    // A name can resolve to anything; this one resolves to Windows itself.
    let (request, _run) = request(&Sandbox::new("image").allow_hosts(&["localhost"]));
    let network = request.network.unwrap();
    let (egress, ingress) = (network.egress.unwrap(), network.ingress.unwrap());
    let defaults = [egress.default, ingress.default, ingress.host_loopback];
    assert_eq!(defaults, [const { Some(NetworkAction::Deny) }; 3]);

    let https = NetworkPortPolicy { protocol: Some(NetworkProtocol::Tcp), port: Some(443), end_port: None };
    let mut allowed = Vec::new();
    for rule in egress.allow.unwrap() {
        assert_eq!(rule.ports, Some(vec![https.clone()]));
        allowed.extend(rule.to.expect("a rule without addresses allows all").into_iter().map(|to| to.cidr));
    }
    for (what, address, expected) in [
        ("GitHub", "140.82.112.3", true),
        ("Anthropic", "160.79.104.10", true),
        ("any other public address", "8.8.8.8", false),
        ("Windows", "127.0.0.1", false),
        ("the local network", "192.168.1.1", false),
        ("a cloud metadata service", "169.254.169.254", false),
    ] {
        let address = u32::from(address.parse::<Ipv4Addr>().unwrap());
        assert_eq!(allowed.iter().any(|cidr| addresses(cidr).contains(&address)), expected, "{what}");
    }
}

/// WSLC can't start a container with a mount whose path is too long.
#[test]
fn a_git_folder_too_long_to_mount_does_not_stop_the_run_but_is_warned_about() {
    let root = PathBuf::from(paths::host_path(&scratch("long")).unwrap());
    let dot_git = root.join("a".repeat(150)).join("b".repeat(150)).join(".git");
    write(dot_git.join("config"), "");
    let messages = Arc::new(Mutex::new(Vec::new()));
    let log = messages.clone();
    let sandbox = Sandbox::new("image")
        .share(&root, ReadWrite)
        .progress(Messages::new(move |message| log.lock().unwrap().push(message.to_string())), "");
    let (request, mut run) = request(&sandbox);
    assert_eq!(shares(&request), BTreeMap::from([(root, ReadWrite)]));
    let warned = || {
        let messages = std::mem::take(&mut *messages.lock().unwrap());
        assert!(messages.iter().any(|m| m.contains(dot_git.to_str().unwrap())), "{messages:?}");
    };
    warned();
    run.guard.report();
    warned();
}

#[test]
fn code_left_for_windows_to_run_is_reported() {
    // The repository's hooks folder, what is written during the run, and the path the user is
    // warned about.
    type Row = (&'static str, &'static str, &'static [&'static str], Option<&'static str>);
    let rows: [Row; 11] = [
        ("an edited file isn't", ".husky", &[r"app\main.rs"], None),
        ("a new repository", ".husky", &[r"app\new\.git\config"], Some(r"app\new\.git")),
        (
            "however deep it is",
            ".husky",
            &[r"app\a\b\c\d\e\f\g\h\i\j\k\l\m\.git\config"],
            Some(r"app\a\b\c\d\e\f\g\h\i\j\k\l\m\.git"),
        ),
        (
            "a new bare repository",
            ".husky",
            &[r"app\new\HEAD", r"app\new\objects\a", r"app\new\refs\a", r"app\new\config"],
            Some(r"app\new"),
        ),
        ("one that uses another's config", ".husky", &[r"app\new\HEAD", r"app\new\commondir"], Some(r"app\new")),
        (
            "changed settings of a bare repository with work trees in it",
            ".husky",
            &[r"app\trees\config"],
            Some(r"app\trees"),
        ),
        ("a changed hook outside .git", ".husky", &[r"app\.husky\pre-commit"], Some(r"app\.husky")),
        ("a hook that Husky 9 runs", ".husky/_", &[r"app\.husky\pre-commit"], Some(r"app\.husky")),
        ("a new entry in an agent's config", ".husky", &[r"config\hooks.json"], Some("config")),
        (
            "a hook edited in place, keeping its size and time",
            ".husky",
            &[r"app\.husky\lib\run.sh"],
            Some(r"app\.husky"),
        ),
        ("an agent's config file edited the same way", ".husky", &[r"config\settings.json"], Some("config")),
    ];
    for (i, (rule, hooks, written, reported)) in rows.into_iter().enumerate() {
        let root = scratch(&format!("report-{i}"));
        let app = root.join("app");
        write(app.join(hooks).join("commit-msg"), "");
        write(app.join(r"trees\main\.git"), "gitdir: ../worktrees/main");
        for existing in [r"app\.husky\lib\run.sh", r"config\settings.json"] {
            write(root.join(existing), "initial");
        }
        for args in [&["init", "-q"][..], &["config", "core.hooksPath", hooks], &["init", "-q", "--bare", "trees"]] {
            assert!(Command::new("git").arg("-C").arg(&app).args(args).status().unwrap().success());
        }
        let messages = Arc::new(Mutex::new(Vec::new()));
        let log = messages.clone();
        let sandbox = Sandbox::new("image")
            .working_dir(&app)
            .config(HostConfig::dir(root.join("config")).writable_only(&["data/"], &["settings.json"], ""))
            .progress(Messages::new(move |message| log.lock().unwrap().push(message.to_string())), "");
        let (_, mut run) = request(&sandbox);
        messages.lock().unwrap().clear();

        for file in written {
            let file = root.join(file);
            let time = file.metadata().and_then(|meta| meta.modified());
            write(file.clone(), "changed");
            if let Ok(time) = time {
                File::options().write(true).open(&file).unwrap().set_modified(time).unwrap();
            }
        }
        run.guard.report();

        let messages = messages.lock().unwrap();
        assert_eq!(messages.len(), reported.iter().len(), "{rule}: {messages:?}");
        if let Some(path) = reported {
            let path = paths::host_path(&root.join(path)).unwrap();
            assert!(messages[0].contains(&path), "{rule}: {messages:?}");
        }
    }
}
