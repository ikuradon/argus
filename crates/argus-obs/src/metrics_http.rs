//! A minimal `/metrics` listener: one thread, one request per connection, `Connection: close`.
//!
//! Used where a process has no HTTP server of its own (`argus ingest`, whose answer also carries the mirror registry). Every
//! scrape calls `render`; `None` answers 500. Anything but `GET /metrics` answers 404.

use std::{
  io::{self, Read, Write},
  net::{SocketAddr, TcpListener, TcpStream},
  thread,
  time::Duration,
};

/// Bind `address` and answer scrapes on a named background thread. Returns the bound address.
pub fn listen<F>(address: SocketAddr, thread_name: &str, render: F) -> io::Result<SocketAddr>
where
  F: Fn() -> Option<String> + Send + 'static,
{
  let listener = TcpListener::bind(address)?;
  let bound = listener.local_addr()?;
  thread::Builder::new()
    .name(thread_name.into())
    .spawn(move || {
      for stream in listener.incoming() {
        match stream {
          Ok(stream) => {
            // A scraper that went away is not the process's problem.
            let _ = answer(stream, &render);
          }
          Err(_) => thread::sleep(Duration::from_millis(100)),
        }
      }
    })?;
  Ok(bound)
}

fn answer(mut stream: TcpStream, render: &impl Fn() -> Option<String>) -> io::Result<()> {
  const LIMIT: Duration = Duration::from_secs(2);
  stream.set_read_timeout(Some(LIMIT))?;
  stream.set_write_timeout(Some(LIMIT))?;
  let mut request = [0; 4096];
  let mut read = 0;
  // Read the whole header block: closing with unread input would reset the connection.
  while read < request.len() && !request[..read].windows(4).any(|w| w == b"\r\n\r\n") {
    let count = stream.read(&mut request[read..])?;
    if count == 0 {
      break;
    }
    read += count;
  }
  let (status, body) = if request[..read].starts_with(b"GET /metrics ") {
    match render() {
      Some(body) => ("200 OK", body),
      None => ("500 Internal Server Error", String::new()),
    }
  } else {
    ("404 Not Found", String::new())
  };
  write!(
    stream,
    "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
    body.len()
  )
}

/// GET `path` from a listener, for tests: the whole response, head and body.
#[doc(hidden)]
pub fn get(address: SocketAddr, path: &str) -> io::Result<String> {
  let mut stream = TcpStream::connect(address)?;
  write!(stream, "GET {path} HTTP/1.0\r\nHost: argus\r\n\r\n")?;
  let mut response = String::new();
  stream.read_to_string(&mut response)?;
  Ok(response)
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
  };

  #[test]
  fn answers_metrics_and_nothing_else() {
    let fail = Arc::new(AtomicBool::new(false));
    let render = {
      let fail = Arc::clone(&fail);
      move || (!fail.load(Ordering::SeqCst)).then(|| "x 1\n".to_owned())
    };
    let address = listen("127.0.0.1:0".parse().unwrap(), "test-metrics", render).unwrap();
    let response = get(address, "/metrics").unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert!(response.ends_with("\r\n\r\nx 1\n"), "{response}");
    assert!(get(address, "/").unwrap().starts_with("HTTP/1.1 404 "));
    fail.store(true, Ordering::SeqCst);
    assert!(
      get(address, "/metrics")
        .unwrap()
        .starts_with("HTTP/1.1 500 ")
    );
  }
}
