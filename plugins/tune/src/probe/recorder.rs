//! The stand-in endpoint's transport: a small HTTP server on a loopback port that keeps every
//! request it receives and answers each with what a responder returns. It speaks only what an
//! engine's client needs from a model server (one request per connection, a body with a
//! `Content-Length`), over `std::net`: a loopback stub is not worth an HTTP dependency.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a connection may take to send its request or accept its response.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);
/// The largest body kept: the port is open to every local process while the probe runs.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
/// How often the accept loop looks for a connection, and for the end of the recording.
const ACCEPT_INTERVAL: Duration = Duration::from_millis(10);

/// One request as it arrived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    pub method: String,
    /// The request target, query included.
    pub target: String,
    /// Names in lower case, in the order sent.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    /// The target without its query.
    pub fn path(&self) -> &str {
        self.target
            .split_once('?')
            .map_or(self.target.as_str(), |(path, _)| path)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

/// What the stand-in answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

/// Answers a request; called with one request at a time, in the order they arrived.
pub type Responder = Box<dyn FnMut(&Recorded) -> Response + Send>;

struct Shared {
    responder: Mutex<Responder>,
    served: Mutex<Vec<(Recorded, u16)>>,
    last_request: Mutex<Option<Instant>>,
    stopped: AtomicBool,
}

/// The running server. Dropping it stops the accept loop.
pub struct Recorder {
    address: String,
    shared: Arc<Shared>,
    accepting: Option<JoinHandle<()>>,
}

impl Recorder {
    /// Listens on a free loopback port.
    pub fn start(responder: Responder) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let address = format!("http://{}", listener.local_addr()?);
        let shared = Arc::new(Shared {
            responder: Mutex::new(responder),
            served: Mutex::new(Vec::new()),
            last_request: Mutex::new(None),
            stopped: AtomicBool::new(false),
        });
        let accepting = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || accept(&listener, &shared)
        });
        Ok(Self {
            address,
            shared,
            accepting: Some(accepting),
        })
    }

    /// `http://127.0.0.1:<port>`.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Every request so far with the status it was answered with, in the order they arrived.
    pub fn served(&self) -> Vec<(Recorded, u16)> {
        self.shared.served.lock().unwrap().clone()
    }

    /// How long ago the last request arrived; `None` before the first.
    pub fn quiet_for(&self) -> Option<Duration> {
        self.shared
            .last_request
            .lock()
            .unwrap()
            .map(|at| at.elapsed())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Relaxed);
        if let Some(accepting) = self.accepting.take() {
            let _ = accepting.join();
        }
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>) {
    while !shared.stopped.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let shared = Arc::clone(shared);
                std::thread::spawn(move || {
                    // A client that hangs up or sends what is not HTTP is its own problem: the
                    // probe reports the requests that did arrive.
                    let _ = serve(stream, &shared);
                });
            }
            Err(_) => std::thread::sleep(ACCEPT_INTERVAL),
        }
    }
}

fn serve(stream: TcpStream, shared: &Shared) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(CONNECTION_TIMEOUT))?;
    stream.set_write_timeout(Some(CONNECTION_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let Some(request) = read_request(&mut reader)? else {
        return Ok(());
    };
    let response = {
        let mut responder = shared.responder.lock().unwrap();
        *shared.last_request.lock().unwrap() = Some(Instant::now());
        let response = responder(&request);
        shared
            .served
            .lock()
            .unwrap()
            .push((request.clone(), response.status));
        response
    };
    write_response(stream, &request, &response)
}

/// One request off the wire; `None` for a connection closed before it sent one.
// shortcut: one request per connection with a `Content-Length` body, which is what Claude Code
// sends; an engine whose client sends chunked bodies needs them read here.
fn read_request(reader: &mut impl BufRead) -> std::io::Result<Option<Recorded>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut words = line.split_whitespace();
    let (Some(method), Some(target)) = (words.next(), words.next()) else {
        return Ok(None);
    };
    let (method, target) = (method.to_owned(), target.to_owned());
    let mut headers = Vec::new();
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .filter(|length| *length <= MAX_BODY_BYTES)
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Some(Recorded {
        method,
        target,
        headers,
        body,
    }))
}

fn write_response(
    mut stream: TcpStream,
    request: &Recorded,
    response: &Response,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason(response.status),
        response.content_type,
        response.body.len()
    );
    stream.write_all(head.as_bytes())?;
    if request.method != "HEAD" {
        stream.write_all(&response.body)?;
    }
    stream.flush()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        404 => "Not Found",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn exchange(address: &str, request: &str) -> String {
        let mut stream = TcpStream::connect(address.strip_prefix("http://").unwrap()).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    #[test]
    fn a_request_is_kept_whole_and_answered_by_the_responder() {
        let recorder = Recorder::start(Box::new(|request| Response {
            status: 200,
            content_type: "text/plain",
            body: format!("{} bytes", request.body.len()).into_bytes(),
        }))
        .unwrap();
        assert_eq!(recorder.quiet_for(), None);

        let response = exchange(
            recorder.address(),
            "POST /v1/messages?beta=true HTTP/1.1\r\nHost: x\r\nUser-Agent: engine/1\r\n\
             Content-Length: 12\r\n\r\n{\"a\":\"żó\"}",
        );
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.ends_with("\r\n\r\n12 bytes"), "{response}");

        let served = recorder.served();
        assert_eq!(served.len(), 1);
        let (request, status) = &served[0];
        assert_eq!(*status, 200);
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, "/v1/messages?beta=true");
        assert_eq!(request.path(), "/v1/messages");
        assert_eq!(request.header("user-agent"), Some("engine/1"));
        assert_eq!(request.body, "{\"a\":\"żó\"}".as_bytes());
        assert!(recorder.quiet_for().is_some());
    }

    #[test]
    fn a_head_request_gets_the_head_only_and_requests_keep_their_order() {
        let recorder = Recorder::start(Box::new(|_| Response {
            status: 404,
            content_type: "application/json",
            body: b"{}".to_vec(),
        }))
        .unwrap();
        let head = exchange(recorder.address(), "HEAD /api/hello HTTP/1.1\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"), "{head}");
        assert!(head.ends_with("\r\n\r\n"), "{head}");
        exchange(recorder.address(), "GET /second HTTP/1.1\r\n\r\n");
        let targets: Vec<(String, u16)> = recorder
            .served()
            .into_iter()
            .map(|(request, status)| (request.target, status))
            .collect();
        assert_eq!(
            targets,
            [("/api/hello".to_owned(), 404), ("/second".to_owned(), 404)]
        );
    }
}
