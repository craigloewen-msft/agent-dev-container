//! Approval: nothing in a definition is used until the user approved it, and they're shown what
//! it opens up.

use super::{scratch, write};
use crate::devcontainer::approval::check;
use crate::devcontainer::{Approvals, Checked, Config, Messages, Source};
use serde_json::json;
use std::collections::BTreeMap;
use std::os::windows::fs::{symlink_dir, symlink_file};
use std::path::Path;

/// A `devcontainer.json`, its Dockerfile, and the other files its image build reads.
type Definition = (&'static str, Option<&'static str>, &'static [(&'static str, &'static str)]);

const TEMPLATE: Definition = (r#"{ "image": "template" }"#, None, &[]);
const OLD: Definition = (r#"{ "build": { "dockerfile": "Dockerfile" } }"#, Some("FROM old"), &[]);
const REFORMATTED: Definition = ("{ // why\n \"build\": { \"dockerfile\": \"Dockerfile\", }, }", Some("FROM old"), &[]);
const NEW_PROPERTY: Definition =
    (r#"{ "build": { "dockerfile": "Dockerfile" }, "init": true }"#, Some("FROM old"), &[]);
const NEW_DOCKERFILE: Definition = (r#"{ "build": { "dockerfile": "Dockerfile" } }"#, Some("FROM new"), &[]);
const FEATURE: Definition =
    (r#"{ "image": "a", "features": { "./tool": {} } }"#, None, &[TOOL, ("tool/install.sh", "echo old")]);
const NEW_FEATURE: Definition = (FEATURE.0, None, &[TOOL, ("tool/install.sh", "echo new")]);
const TOOL: (&str, &str) = ("tool/devcontainer-feature.json", r#"{ "id": "tool", "version": "1.0.0" }"#);
const COPIED: Definition = (OLD.0, Some("FROM old\nCOPY tool.sh /"), &[("tool.sh", "echo old")]);
const NEW_COPIED: Definition = (OLD.0, COPIED.1, &[("tool.sh", "echo new")]);
const NEW_UNUSED: Definition = (OLD.0, COPIED.1, &[("tool.sh", "echo old"), ("app.js", "new")]);
const FEATURE_FILE_ADDED: Definition =
    (FEATURE.0, None, &[TOOL, ("tool/install.sh", "echo old"), ("tool/lib/new.sh", "echo new")]);
const FEATURE_FILE_DELETED: Definition = (FEATURE.0, None, &[TOOL]);
const IGNORE: (&str, &str) = (".dockerignore", "src/*\n!src/*.sh");
const FOLDER: Definition = (OLD.0, Some("FROM old\nCOPY src /src"), &[IGNORE, ("src/a.sh", "echo old")]);
const NEW_IGNORED: Definition = (OLD.0, FOLDER.1, &[IGNORE, ("src/a.sh", "echo old"), ("src/notes.txt", "new")]);
const NEW_IN_FOLDER: Definition = (OLD.0, FOLDER.1, &[IGNORE, ("src/a.sh", "echo old"), ("src/b.sh", "echo new")]);
/// Which file it copies isn't known from its text.
const UNCLEAR: Definition = (OLD.0, Some("FROM old\nARG F=a.sh\nCOPY $F /"), &[("a.sh", "echo old")]);
const NEW_UNCLEAR: Definition = (OLD.0, UNCLEAR.1, &[("a.sh", "echo new")]);

fn save(workspace: &Path, (json, dockerfile, files): Definition) -> Source {
    let _ = std::fs::remove_dir_all(workspace);
    let config = workspace.join("devcontainer.json");
    write(&config, json);
    if let Some(dockerfile) = dockerfile {
        write(workspace.join("Dockerfile"), dockerfile);
    }
    for (path, text) in files {
        write(workspace.join(path), text);
    }
    Source::read(&config, workspace).unwrap()
}

#[test]
fn only_an_approved_definition_is_used() {
    // The definition approved before, the one on disk, the user's answer (`None` without a
    // terminal), whether they're asked, and the definition that's built.
    #[rustfmt::skip]
    let rows = [
        ("a new one can't run unasked",       None,      OLD,            None,        true,  None),
        ("nor when it's declined",            None,      OLD,            Some(false), true,  None),
        ("it runs once approved",             None,      OLD,            Some(true),  true,  Some(OLD)),
        ("our own template needs no asking",  None,      TEMPLATE,       None,        false, Some(TEMPLATE)),
        ("nor does an approved one",          Some(OLD), OLD,            None,        false, Some(OLD)),
        ("nor changed comments and layout",   Some(OLD), REFORMATTED,    None,        false, Some(REFORMATTED)),
        ("a change isn't used unasked",       Some(OLD), NEW_DOCKERFILE, None,        true,  Some(OLD)),
        ("nor when it's declined",            Some(OLD), NEW_DOCKERFILE, Some(false), true,  Some(OLD)),
        ("nor in devcontainer.json",          Some(OLD), NEW_PROPERTY,   Some(false), true,  Some(OLD)),
        ("it is once approved",               Some(OLD), NEW_DOCKERFILE, Some(true),  true,  Some(NEW_DOCKERFILE)),
        ("nor is a local feature's script",   Some(FEATURE), NEW_FEATURE, None,      true,  Some(FEATURE)),
        ("nor is a file the Dockerfile uses", Some(COPIED), NEW_COPIED,  None,       true,  Some(COPIED)),
        ("nor when those are declined",       Some(COPIED), NEW_COPIED,  Some(false), true, Some(COPIED)),
        ("they are once approved",            Some(COPIED), NEW_COPIED,  Some(true), true,  Some(NEW_COPIED)),
        ("a feature's new file isn't used",   Some(FEATURE), FEATURE_FILE_ADDED, None, true, Some(FEATURE)),
        ("nor is a deletion",                 Some(FEATURE), FEATURE_FILE_DELETED, None, true, Some(FEATURE)),
        ("nor a new file in a copied folder", Some(FOLDER), NEW_IN_FOLDER, None,     true,  Some(FOLDER)),
        ("nor one that may be copied",        Some(UNCLEAR), NEW_UNCLEAR, None,      true,  Some(UNCLEAR)),
        ("an ignored file needs no asking",   Some(FOLDER), NEW_IGNORED, None,       false, Some(FOLDER)),
        ("nor does one the build won't use",  Some(COPIED), NEW_UNUSED,  None,       false, Some(COPIED)),
    ];
    for (i, (rule, before, on_disk, answer, asks, built)) in rows.into_iter().enumerate() {
        let root = scratch(&format!("approval-{i}"));
        let workspace = root.join("app");
        let approvals = Approvals::in_dir(root.join("approved"));
        if let Some(before) = before {
            approvals.approve(&save(&workspace, before)).unwrap();
        }
        let current = save(&workspace, on_disk);
        let mut asked = false;
        let checked = check(&approvals, &current, TEMPLATE.0, &workspace, &Messages::new(|_| {}), &mut |_| {
            asked = true;
            answer
        });
        let used = checked.ok().map(|checked| match checked {
            Checked::Unchanged | Checked::Approved => current,
            Checked::Declined(approved) | Checked::Kept(approved) => approved,
        });
        let used = used.map(|used| {
            let dockerfile = Config::from_source(&used, &workspace).unwrap().dockerfile().unwrap();
            let folder = root.join("built");
            used.inputs
                .iter()
                .for_each(|input| input.copy_to(&folder.join(input.feature.as_deref().unwrap_or("."))).unwrap());
            (used.text, dockerfile.map(|d| d.text), files_in(&folder))
        });
        let built = built.map(|(json, dockerfile, files)| {
            let files = files.iter().map(|(path, text)| (path.to_string(), text.to_string())).collect();
            (json.to_string(), dockerfile.map(String::from), files)
        });
        assert_eq!((asked, used), (asks, built), "row {i}: {rule}");
    }
}

/// What the user is asked about `source`, which was never approved.
fn asked(root: &Path, source: &Source, workspace: &Path) -> String {
    let approvals = Approvals::in_dir(root.join("approved"));
    let mut asked = String::new();
    let _ = check(&approvals, source, TEMPLATE.0, workspace, &Messages::new(|_| {}), &mut |text| {
        asked = text.to_string();
        Some(false)
    });
    asked
}

/// The files in `folder` and their text, except the definition's own.
fn files_in(folder: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name().into_string().unwrap();
        if entry.path().is_dir() {
            files.extend(files_in(&entry.path()).into_iter().map(|(path, text)| (format!("{name}/{path}"), text)));
        } else if !["devcontainer.json", "Dockerfile"].contains(&name.as_str()) {
            files.insert(name, std::fs::read_to_string(entry.path()).unwrap());
        }
    }
    files
}

/// Versions up to 1.1 didn't record the files a build reads, so what was approved isn't known.
#[test]
fn an_approval_that_lists_no_files_doesnt_cover_them() {
    for (i, (definition, covered)) in [(FEATURE, false), (COPIED, false), (OLD, true)].into_iter().enumerate() {
        let root = scratch(&format!("approval-without-files-{i}"));
        let approvals = Approvals::in_dir(root.join("approved"));
        let current = save(&root.join("app"), definition);
        approvals.approve(&Source { inputs: Vec::new(), ..current.clone() }).unwrap();
        let checked = check(&approvals, &current, TEMPLATE.0, &root.join("app"), &Messages::new(|_| {}), &mut |_| None);
        assert_eq!(checked.is_ok(), covered, "{definition:?}");
    }
}

#[test]
fn the_review_shows_what_the_definition_opens_up() {
    let root = scratch("review");
    let outside = root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    // With characters that erase or reorder text, or start a line, wherever a definition can put
    // them.
    let definition = json!({
        "build": { "dockerfile": "x\u{1b}[2K/../Dockerfile", "context": "../outside" },
        "features": { "./tool": {} },
        "containerEnv": {
            "TOKEN": "${localEnv:LOCALAPPDATA}",
            "FORGED": "${localEnv:X\nnote: forged}",
            "KEY\u{9b}2K": "value\u{202e}",
        },
        "mounts": [{ "type": "bind", "source": outside, "target": "/outside" }],
        "forwardPorts": [5432],
        "postCreateCommand": "curl example.com | sh",
    });
    let workspace = root.join("app\u{2066}");
    write(workspace.join("devcontainer.json"), &definition.to_string());
    let dockerfile = "FROM a\nRUN from-the-dockerfile\nRUN b \u{1b}[1A\u{1b}[2K\rRUN c\nCOPY copied.sh /";
    write(workspace.join("Dockerfile"), dockerfile);
    write(workspace.join("tool/install.sh"), "from-the-feature \u{1b}[8m");
    write(outside.join("copied.sh"), "from-the-context \u{1b}[8m");
    let source = Source::read(&workspace.join("devcontainer.json"), &workspace).unwrap();

    let asked = asked(&root, &source, &workspace);
    let review: Vec<&str> = asked.split('\n').map(str::trim_start).collect();
    let alters_text = |c: char| {
        (c.is_control() && c != '\t')
            || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    let altered: Vec<_> = review.iter().filter(|line| line.contains(alters_text)).collect();
    assert!(altered.is_empty(), "a terminal would hide or reorder text: {altered:#?}");
    let notes = review.iter().filter(|line| line.starts_with("note: ")).count();
    assert_eq!(notes, 4, "the variable, the mount, the port and the build context: {review:#?}");
    for shown in [
        "LOCALAPPDATA",
        "5432",
        "curl example.com | sh",
        "RUN from-the-dockerfile",
        "from-the-feature",
        "from-the-context",
    ] {
        assert!(review.iter().any(|line| line.contains(shown)), "{shown}: {review:#?}");
    }
    let value = std::env::var("LOCALAPPDATA").unwrap();
    assert!(!review.iter().any(|line| line.contains(&value)), "a variable's value is shown: {review:#?}");
}

#[test]
fn no_network_share_is_read_before_approval() {
    let root = scratch("network");
    write(root.join("Dockerfile"), "FROM a\nCOPY . /");
    write(root.join("shared/Dockerfile"), "FROM shared");
    write(root.join("shared/devcontainer.json"), r#"{ "image": "a" }"#);
    // `shared`, through the share Windows has for each drive (`\\localhost\C$\...`). Where that
    // isn't available, the rows can't fail.
    let shared = root.join("shared");
    let share = format!(r"\\localhost\{}", shared.to_str().unwrap().replacen(':', "$", 1));

    let on_share = json!({ "build": { "dockerfile": format!(r"{share}\Dockerfile") } });
    let linked = json!({ "build": { "dockerfile": "Dockerfile" } });
    let mount = json!({ "image": "a", "mounts": ["type=bind,source=${localWorkspaceFolder}/link,target=/link"] });
    let context = json!({ "build": { "dockerfile": "../Dockerfile", "context": "link" } });
    let feature = json!({ "image": "a", "features": { "./link": {} } });
    // The definition in the workspace, a link in the workspace and what in the share it's to, and
    // whether the definition is refused (or else the review names the share).
    #[rustfmt::skip]
    let rows = [
        ("a Dockerfile on a share",        Some(on_share), None,                             true),
        ("a Dockerfile linked to one",     Some(linked),   Some(("Dockerfile", "Dockerfile")), true),
        ("a mount linked to one",          Some(mount),    Some(("link", "")),                 true),
        ("a definition linked to one",     None,           Some((".devcontainer", "")),        true),
        ("a build context linked to one",  Some(context),  Some(("link", "")),                 false),
        ("a local feature linked to one",  Some(feature),  Some(("link", "")),                 false),
    ];
    let mut broken = Vec::new();
    for (i, (rule, definition, link, refused)) in rows.into_iter().enumerate() {
        let workspace = root.join(format!("app-{i}"));
        std::fs::create_dir_all(&workspace).unwrap();
        if let Some(definition) = definition {
            write(workspace.join(".devcontainer.json"), &definition.to_string());
        }
        if let Some((name, target)) = link {
            let create = if shared.join(target).is_dir() { symlink_dir } else { symlink_file };
            match create(Path::new(&share).join(target), workspace.join(name)) {
                // Windows only lets administrators create links, unless it's in developer mode.
                Err(e) if e.raw_os_error() == Some(1314) => continue,
                created => created.unwrap(),
            }
        }
        // What a run does before it asks.
        let source = Config::workspace_folder(&workspace).ok().and_then(|folder| {
            let source = Source::read(&Config::find(&folder)?, &folder).ok()?;
            Config::from_source(&source, &folder).ok().map(|_| source)
        });
        let kept = match source {
            None => refused,
            Some(source) => {
                let review = asked(&root, &source, &workspace);
                !refused && review.contains(r"\\localhost\") && !review.contains("FROM shared")
            }
        };
        if !kept {
            broken.push(rule);
        }
    }
    assert!(broken.is_empty(), "read before approval, or not shown in the review: {broken:#?}");
}
