//! The local views of remote artifacts. A diff opens on its host and is shown through a proxy;
//! every other kind opens read-only on the local mirror, and Neovim reloads it as soon as the
//! watcher swaps a new working copy in. An html artifact opens in the browser instead.

use std::path::Path;
use std::process::Stdio;

use tx_client::remote::{REMOTE_PROXY_VERB, remote_artifact_bound};
use tx_client::tmux::Ui;
use tx_client::views::{
    self, ARTIFACT_OWNER_OPTION, ARTIFACT_REFERENCE_OPTION, REMOTE_ARTIFACT_OWNER_OPTION,
    REMOTE_HOST_OPTION, REMOTE_STATE_OPTION, View, ViewKind, ViewRequest, sanitize,
};
use tx_core::{TxCore, VerbError};

use crate::mirror::FetchedRemoteArtifact;

const REMOTE_RELOAD_DEBOUNCE_MS: u64 = 30;

/// The local view name for a remote artifact: sanitized title (plus `-diff` / `-tour`), with
/// the id's first 8 chars appended on collision (same convention as local artifact views).
pub fn view_name(ui: &Ui, artifact: &FetchedRemoteArtifact) -> String {
    let suffix = match artifact.kind.as_str() {
        "diff" => "-diff",
        "tour" => "-tour",
        _ => "",
    };
    let base = sanitize(&format!("{}{suffix}", artifact.display_name()));
    if ui.has_session(&base) {
        let short: String = artifact.id.chars().take(8).collect();
        return format!("{base}-{}", sanitize(&short));
    }
    base
}

fn lua_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Neovim `-c` command that watches the local mirror directory with `vim.uv.new_fs_event()`
/// (plus a local `vim.uv.new_fs_poll()` backstop for macOS FSEvents startup/symlink races) and
/// reloads the read-only buffer via `checktime` as soon as the host watcher atomically swaps
/// `current<ext>` into place. Zero SSH calls from Neovim.
pub fn refresh_lua(watch_directory: &Path, local_path: &Path) -> String {
    let quoted_dir = lua_string(&watch_directory.to_string_lossy());
    let quoted_file = lua_string(&local_path.to_string_lossy());
    format!(
        "lua local uv = vim.uv or vim.loop; \
         vim.api.nvim_create_autocmd({{'FocusGained', 'BufEnter'}}, {{ callback = function() pcall(vim.cmd, 'silent! checktime') end }}); \
         if uv then \
           local fs_event = uv.new_fs_event(); \
           local fs_poll = uv.new_fs_poll(); \
           local debounce = uv.new_timer(); \
           _G.tx_remote_artifact_watch = {{ fs_event = fs_event, fs_poll = fs_poll, debounce = debounce }}; \
           local function schedule_reload() \
             debounce:stop(); \
             debounce:start({REMOTE_RELOAD_DEBOUNCE_MS}, 0, vim.schedule_wrap(function() \
               pcall(vim.cmd, 'silent! checktime') \
             end)) \
           end; \
           local target_dir = uv.fs_realpath({quoted_dir}) or {quoted_dir}; \
           fs_event:start(target_dir, {{}}, function(err) if not err then schedule_reload() end end); \
           fs_poll:start({quoted_file}, 250, function(err) if not err then schedule_reload() end end); \
           vim.api.nvim_create_autocmd('VimLeavePre', {{ callback = function() \
             pcall(function() fs_event:stop(); fs_event:close() end); \
             pcall(function() fs_poll:stop(); fs_poll:close() end); \
             pcall(function() debounce:stop(); debounce:close() end) \
           end }}) \
         end"
    )
}

fn proxy_argv(core: &TxCore, host: &str, remote_session: &str, local_session: &str) -> Vec<String> {
    let mut argv = vec![tx_core::sdk::tx_bin().to_string_lossy().into_owned()];
    argv.extend(core.config().cli_arguments());
    argv.extend([
        REMOTE_PROXY_VERB.to_owned(),
        host.to_owned(),
        remote_session.to_owned(),
        "--view".to_owned(),
        local_session.to_owned(),
    ]);
    argv
}

/// Opens a local view for a remote artifact, ensuring the per-host real-time watcher is running.
/// Remote diff artifacts open on the remote host and attach via a local tmux proxy; other kinds
/// open read-only on the local mirror with instant `fs_event` reload in Neovim.
pub fn open(
    core: &TxCore,
    ui: &Ui,
    host: &str,
    owner_agent: &str,
    artifact: &FetchedRemoteArtifact,
    tags: &[String],
    editor: &str,
) -> Result<View, VerbError> {
    crate::mirror::ensure_artifact_watcher(core, host);
    let name = view_name(ui, artifact);
    let bound = remote_artifact_bound(host, &artifact.id);
    let working_directory = artifact
        .local_path
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"));
    let owner = format!("{host}:{owner_agent}");

    if artifact.kind == "diff" {
        let remote_session =
            crate::mirror::open_remote_artifact_view(core, host, &artifact.id)
                .map_err(VerbError::Failed)?;
        let proxy_argv = proxy_argv(core, host, &remote_session, &name);
        let view = views::open(
            ui,
            &ViewRequest {
                name: &name,
                kind: ViewKind::Diff,
                program: &proxy_argv[0],
                arguments: &proxy_argv[1..],
                working_directory,
                tags,
                parent_id: None,
                bound: Some(&bound),
            },
        )
        .map_err(failed)?;
        for (option, value) in [
            (REMOTE_ARTIFACT_OWNER_OPTION, owner.as_str()),
            (REMOTE_HOST_OPTION, host),
            (REMOTE_STATE_OPTION, "connecting"),
        ] {
            ui.set_session_option(&view.name, option, value)
                .map_err(failed)?;
        }
        return Ok(view);
    }

    let local_path = artifact.local_path.to_string_lossy().into_owned();
    let arguments = if views::is_nvim(editor) {
        vec![
            "-R".to_owned(),
            "-c".to_owned(),
            "set autoread".to_owned(),
            "-c".to_owned(),
            refresh_lua(working_directory, &artifact.local_path),
            local_path,
        ]
    } else {
        vec![local_path]
    };
    let view = views::open(
        ui,
        &ViewRequest {
            name: &name,
            kind: ViewKind::Editor,
            program: editor,
            arguments: &arguments,
            working_directory,
            tags,
            parent_id: None,
            bound: Some(&bound),
        },
    )
    .map_err(failed)?;
    let reference = views::artifact_reference(&artifact.id, artifact.title.as_deref());
    for (option, value) in [
        (REMOTE_ARTIFACT_OWNER_OPTION, owner.as_str()),
        (ARTIFACT_OWNER_OPTION, owner.as_str()),
        (ARTIFACT_REFERENCE_OPTION, reference.as_str()),
    ] {
        ui.set_session_option(&view.name, option, value)
            .map_err(failed)?;
    }
    Ok(view)
}

/// `file://` and the percent-encoded path.
pub fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

/// Opens `url` with the browser opener (`tx_client::browser`), waiting for the opener to exit.
/// Its stderr is discarded rather than piped: a browser the opener starts inherits the pipe, and
/// reading it would wait for that browser to quit.
pub fn open_in_browser(url: &str) -> Result<(), String> {
    let failed = |detail: String| format!("opening {url} in the browser: {detail}");
    let status = tx_client::browser::command(url)
        .stderr(Stdio::null())
        .status()
        .map_err(|error| failed(error.to_string()))?;
    if status.success() {
        return Ok(());
    }
    Err(failed(format!("the opener {status}")))
}

fn failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(error.to_string())
}
