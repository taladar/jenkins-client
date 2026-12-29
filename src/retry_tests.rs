//! Tests for which requests are retried when the connection fails, against a
//! local server that closes connections without answering.

use pretty_assertions::assert_eq;
use std::error::Error;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};

use crate::api::build::StopMode;
use crate::api::{Jenkins, JenkinsAsync};
use crate::config::{JenkinsAuth, JenkinsInstance};
use crate::types::{BuildNumber, JobName};

/// what the server does with one request
#[derive(Debug, Clone, Copy)]
enum Reply {
    /// close the connection without a response
    Close,
    /// announce a longer body than is sent, then close the connection
    Truncated,
    /// answer with this status line and body
    Answer(&'static str, &'static str),
}

/// a successful answer to `whoami`
const WHOAMI: Reply = Reply::Answer("200 OK", include_str!("../tests/fixtures/whoami.json"));

/// a server that treats each request according to a script
#[derive(Debug)]
struct Server {
    /// where it listens
    address: SocketAddr,
    /// the request lines received so far
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// start a server; once the script is used up its last reply is repeated
    fn start(script: Vec<Reply>) -> Result<Self, Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        std::thread::spawn(move || {
            let mut replies = script.into_iter();
            let mut reply = Reply::Close;
            for stream in listener.incoming() {
                reply = replies.next().unwrap_or(reply);
                if stream.and_then(|s| serve(s, reply, &log)).is_err() {
                    break;
                }
            }
        });
        Ok(Self { address, requests })
    }

    /// the configuration to talk to this server
    fn config(&self) -> JenkinsInstance {
        JenkinsInstance {
            url: format!("http://{}/", self.address),
            auth: JenkinsAuth::Anonymous { anonymous: true },
        }
    }

    /// an async client for this server
    fn async_client(&self) -> Result<JenkinsAsync, Box<dyn Error>> {
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(JenkinsAsync::new(http, &self.config())?)
    }

    /// a blocking client for this server
    fn blocking_client(&self) -> Result<Jenkins, Box<dyn Error>> {
        let http = reqwest::blocking::Client::builder().no_proxy().build()?;
        Ok(Jenkins::new(http, &self.config())?)
    }

    /// the methods of the requests received so far
    fn methods(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(|line| line.split(' ').next().map(str::to_owned))
            .collect()
    }
}

/// read one request, record it and reply; the connection is always closed
fn serve(
    mut stream: TcpStream,
    reply: Reply,
    requests: &Mutex<Vec<String>>,
) -> Result<(), std::io::Error> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    // read all of it, or closing the socket resets the connection
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? <= 2 {
            break;
        }
    }
    requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(request_line);
    match reply {
        Reply::Close => Ok(()),
        Reply::Truncated => write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n{{"),
        Reply::Answer(status, body) => write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    }
}

#[tokio::test]
async fn test_get_survives_a_closed_connection() -> Result<(), Box<dyn Error>> {
    let server = Server::start(vec![Reply::Close, WHOAMI])?;
    server.async_client()?.whoami().await?;
    assert_eq!(server.methods(), vec!["GET", "GET"]);
    Ok(())
}

#[test]
fn test_blocking_get_survives_a_closed_connection() -> Result<(), Box<dyn Error>> {
    let server = Server::start(vec![Reply::Close, WHOAMI])?;
    server.blocking_client()?.whoami()?;
    assert_eq!(server.methods(), vec!["GET", "GET"]);
    Ok(())
}

#[tokio::test]
async fn test_get_survives_a_truncated_response() -> Result<(), Box<dyn Error>> {
    let server = Server::start(vec![Reply::Truncated, WHOAMI])?;
    server.async_client()?.whoami().await?;
    assert_eq!(server.methods(), vec!["GET", "GET"]);
    Ok(())
}

#[tokio::test]
async fn test_get_gives_up_after_three_attempts() -> Result<(), Box<dyn Error>> {
    let server = Server::start(vec![Reply::Close])?;
    let result = server.async_client()?.whoami().await;
    assert!(
        matches!(result, Err(crate::Error::ReqwestError(_))),
        "the connection error must be reported, not {result:?}"
    );
    assert_eq!(server.methods(), vec!["GET", "GET", "GET"]);
    Ok(())
}

#[tokio::test]
async fn test_error_status_is_not_retried() -> Result<(), Box<dyn Error>> {
    let server = Server::start(vec![Reply::Answer("500 Internal Server Error", "broken")])?;
    let result = server.async_client()?.whoami().await;
    assert!(
        matches!(result, Err(crate::Error::ApiError { .. })),
        "the error status must be reported, not {result:?}"
    );
    assert_eq!(server.methods(), vec!["GET"]);
    Ok(())
}

#[tokio::test]
async fn test_post_is_not_retried() -> Result<(), Box<dyn Error>> {
    // the 404 answers the crumb request: CSRF protection is disabled
    let server = Server::start(vec![Reply::Answer("404 Not Found", ""), Reply::Close])?;
    let result = server
        .async_client()?
        .stop_build(&JobName("job".to_owned()), BuildNumber(1), StopMode::Abort)
        .await;
    assert!(
        matches!(result, Err(crate::Error::ReqwestError(_))),
        "the connection error must be reported, not {result:?}"
    );
    assert_eq!(server.methods(), vec!["GET", "POST"]);
    Ok(())
}
