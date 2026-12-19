//! `tx neywa transcribe` and `tx neywa talk`: CLI integration tests through the real `tx` and
//! `tx-engine-neywa` binaries, with a stand-in for the model server and one for the recorder.

mod common_cli;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use common_cli::Cli;
use serde_json::json;

/// A recorder: writes its last argument, the file, and runs until it is interrupted.
const RECORDER: &str = "for file; do :; done\n\
    printf RIFF > \"$file\"\n\
    trap 'exit 0' INT\n\
    while :; do sleep 0.1; done";

/// What a stand-in server got: each request line, and its body.
type Requests = Arc<Mutex<Vec<(String, String)>>>;

/// A model server that holds a speech model and hears `heard` in whatever it is sent: the
/// request lines it got, and the bodies of the transcriptions.
fn serve_speech(heard: &'static str) -> (String, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::clone(&seen);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut length = 0;
            let mut expects_continue = false;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                let header = header.to_ascii_lowercase();
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                expects_continue |= header.starts_with("expect:");
            }
            if expects_continue {
                stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let request_line = request_line.trim().trim_end_matches(" HTTP/1.1").to_owned();
            let answer = match request_line.as_str() {
                "GET /health" => json!({
                    "status": "healthy", "loaded_model": "org/qwen4",
                    "loaded_models": {
                        "stt": { "model": "org/speech", "model_kind": "audio_stt" },
                        "text_generation": { "model": "org/qwen4", "model_kind": "text_generation" },
                    },
                }),
                "POST /v1/audio/transcriptions" => json!({ "text": heard }),
                other => panic!("unexpected request {other:?}"),
            }
            .to_string();
            requests
                .lock()
                .unwrap()
                .push((request_line, String::from_utf8_lossy(&body).into_owned()));
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .as_bytes(),
            );
        }
    });
    (format!("http://{address}"), seen)
}

fn configured(cli: &Cli, base_url: &str) {
    cli.write_yaml(&format!(
        "plugins:\n  engine-neywa:\n    settings:\n      base_url: \"{base_url}\"\n      speech_language: en\n"
    ));
}

#[test]
fn a_file_is_sent_to_the_speech_model_the_server_holds_and_its_text_printed() {
    let cli = Cli::new();
    let (base_url, seen) = serve_speech("  Run the tests, please. ");
    configured(&cli, &base_url);
    let audio = cli.dir.path().join("a \"clip\".wav");
    std::fs::write(&audio, "RIFF-the-sound").unwrap();

    assert_eq!(
        cli.ok(&["neywa", "transcribe", audio.to_str().unwrap()]),
        "Run the tests, please.\n"
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].0, "GET /health");
    let (request, form) = &seen[1];
    assert_eq!(request, "POST /v1/audio/transcriptions");
    // The file, the model the server holds for speech, and the language of the settings.
    assert!(form.contains("RIFF-the-sound"), "{form}");
    assert!(
        form.contains("name=\"model\"\r\n\r\norg/speech\r\n"),
        "{form}"
    );
    assert!(form.contains("name=\"language\"\r\n\r\nen\r\n"), "{form}");
}

#[test]
fn a_talk_key_records_and_its_second_press_types_what_was_heard_into_the_pane() {
    if !common_cli::tmux_available() {
        return;
    }
    let cli = Cli::new();
    let (base_url, seen) = serve_speech("spawn a developer");
    configured(&cli, &base_url);
    let path = cli.shim_path(&[("ffmpeg", RECORDER)]);
    let talk = |arguments: &[&str]| {
        let mut words = vec!["neywa", "talk"];
        words.extend_from_slice(arguments);
        let output = cli.run(&words, &[("PATH", path.as_str())], "");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    assert!(
        cli.tmux(&[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "probe",
            "-x",
            "100",
            "-y",
            "10",
            "cat"
        ])
        .status
        .success()
    );
    let pane = cli.tmux_out(&["display-message", "-p", "-t", "=probe:", "#{pane_id}"]);
    let state = cli.state().join("neywa-talk.json");
    let audio = cli.state().join("neywa-talk.wav");

    // The first press records, and says how to end it.
    assert_eq!(
        talk(&[&pane, "nobody"]),
        "● recording: the key again sends it, prefix+C-v drops it\n"
    );
    assert!(state.is_file() && audio.is_file());
    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing is sent while recording"
    );

    // The second ends it: the recording goes to the server and is deleted, and what was heard
    // stands in the pane, typed and not sent.
    assert_eq!(talk(&[&pane, "nobody"]), "heard: spawn a developer\n");
    assert!(!state.exists() && !audio.exists());
    assert!(cli.wait_for(5, || {
        cli.tmux_out(&["capture-pane", "-p", "-t", &pane]) == "spawn a developer"
    }));
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .map(|(request, _)| request.as_str())
            .collect::<Vec<_>>(),
        ["GET /health", "POST /v1/audio/transcriptions"]
    );

    // A recording that is dropped is sent nowhere.
    talk(&[&pane, "nobody"]);
    assert_eq!(talk(&["--cancel", "nobody"]), "recording dropped\n");
    assert!(!state.exists() && !audio.exists());
    assert_eq!(
        talk(&["--cancel", "nobody"]),
        "nothing was being recorded\n"
    );
    assert_eq!(seen.lock().unwrap().len(), 2);
    cli.fails(&["neywa", "talk"], 2);
    let _ = cli.tmux(&["kill-server"]);
}

#[test]
fn a_recorder_that_cannot_record_says_why_at_once_or_at_the_press_that_would_end_it() {
    let cli = Cli::new();
    configured(&cli, "http://127.0.0.1:1");
    let complaint = "tx: neywa: ffmpeg could not record: Input/output error: no such device\n";
    let talk = |recorder: &str| {
        let path = cli.shim_path(&[("ffmpeg", recorder)]);
        cli.run(
            &["neywa", "talk", "%0", "nobody"],
            &[("PATH", path.as_str())],
            "",
        )
    };

    let refused = talk("echo 'Input/output error: no such device' >&2; exit 1");
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert_eq!(String::from_utf8_lossy(&refused.stderr), complaint);
    assert!(!cli.state().join("neywa-talk.json").exists());

    // One that gives up later: the first press took it for recording.
    let slow = "sleep 1; echo 'Input/output error: no such device' >&2; exit 1";
    assert!(talk(slow).status.success());
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let found_gone = talk(slow);
    assert_eq!(found_gone.status.code(), Some(1), "{found_gone:?}");
    assert_eq!(String::from_utf8_lossy(&found_gone.stderr), complaint);
    assert!(!cli.state().join("neywa-talk.json").exists());
}
