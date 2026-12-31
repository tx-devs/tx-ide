//! tx with only the plugins tx-ide keeps (artifact "TX-IDE PLUGIN SPLIT"): a `remotes:` entry and
//! a host cache, readable or not, give no remote rows and no error anywhere.

use std::process::Output;

use tx_tests::Cli;

/// The plugins that stay in tx-ide when the others move to tx-ide-approved-plugins.
const KEPT: [&str; 21] = [
    "ui",
    "home",
    "picker",
    "timeline",
    "attention",
    "labels",
    "keymap",
    "nvim",
    "spawn",
    "edit",
    "chat",
    "kill",
    "nuke",
    "assistant",
    "artifacts",
    "harness-tx",
    "setup",
    "switch",
    "tutor",
    "engine-claude",
    "engine-codex",
];

const CONFIG: &str = "remotes:\n  studio:\n    ssh: studio.invalid\n";

fn cache(format: u32) -> String {
    serde_json::json!({
        "format": format,
        "host": "studio",
        "ssh": "studio.invalid",
        "fetched_at": 4_102_444_800.0,
        "agents": [{
            "host": "studio",
            "target": "studio:builder",
            "remote_tag": "remote:studio",
            "agent": {
                "version": 2,
                "id": "builder",
                "name": "builder",
                "engine": "claude",
                "working_directory": "/remote/repo",
                "roles": [],
                "state": "idle",
                "created_at": 100.0,
                "last_modified_at": 100.0,
                "tags": [],
            },
        }],
    })
    .to_string()
}

/// A sandbox with `plugins`, the `remotes:` entry and a cache of `format` for its host.
fn sandbox(plugins: &[&str], format: u32) -> Cli {
    let cli = Cli::with_plugins_and_fake_engine(plugins);
    cli.write_yaml(CONFIG);
    let remotes = cli.state().join("remotes");
    std::fs::create_dir_all(&remotes).unwrap();
    std::fs::write(remotes.join("studio.json"), cache(format)).unwrap();
    cli
}

/// What each screen's feed prints: the agent list, the picker, the timeline and the plugins.
fn feeds(cli: &Cli) -> Vec<(&'static str, Output)> {
    [
        ("ls --all --json", vec!["ls", "--all", "--json"]),
        ("_list", vec!["_list"]),
        ("_timeline-json", vec!["_timeline-json"]),
        ("plugins --json", vec!["plugins", "--json"]),
    ]
    .into_iter()
    .map(|(name, args)| (name, cli.run(&args, &[], "")))
    .collect()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn the_kept_plugins_show_no_remote_rows_and_no_errors_whatever_the_cache() {
    for format in [1, 99] {
        let cli = sandbox(&KEPT, format);
        for (feed, output) in feeds(&cli) {
            assert!(output.status.success(), "{feed} (format {format}): {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stderr),
                "",
                "{feed} (format {format})"
            );
            assert!(
                !stdout(&output).contains("studio"),
                "{feed} (format {format}): {}",
                stdout(&output)
            );
        }
        let plugins: serde_json::Value =
            serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
        let ids: Vec<&str> = plugins
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect();
        assert!(!ids.contains(&"remote"), "{ids:?}");
        for id in KEPT {
            assert!(ids.contains(&id), "{id} missing from {ids:?}");
        }
    }
}

#[test]
fn with_remote_the_same_cache_gives_its_rows() {
    let cli = sandbox(&[&KEPT[..], &["remote"]].concat(), 1);
    for args in [&["ls", "--all", "--json"][..], &["_list"]] {
        let listing = cli.ok(args);
        assert!(listing.contains("studio"), "{args:?}: {listing}");
    }
}
