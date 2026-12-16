//! The mirror's Prometheus metrics (`argus_mirror_*`) and their `/metrics` listener.

use std::{
  io::{self, Read, Write},
  net::{SocketAddr, TcpListener, TcpStream},
  sync::Arc,
  thread,
  time::Duration,
};

use prometheus::{Gauge, IntCounter, IntGauge, Registry, TextEncoder};

pub(crate) struct Metrics {
  registry: Registry,
  pub generation: IntGauge,
  pub lag_seconds: Gauge,
  pub lag_generations: IntGauge,
  pub indexed: IntCounter,
  pub deleted: IntCounter,
  pub rejected: IntCounter,
  pub reconciles: IntCounter,
  pub held_dropped: IntCounter,
  pub bulk_errors: IntCounter,
  pub opensearch_up: IntGauge,
}

impl Metrics {
  pub fn new() -> Result<Self, prometheus::Error> {
    let registry = Registry::new_custom(Some("argus".into()), None)?;
    let gauge = |name, help| {
      let meter = IntGauge::new(name, help)?;
      registry.register(Box::new(meter.clone()))?;
      Ok::<_, prometheus::Error>(meter)
    };
    let counter = |name, help| {
      let meter = IntCounter::new(name, help)?;
      registry.register(Box::new(meter.clone()))?;
      Ok::<_, prometheus::Error>(meter)
    };
    let lag_seconds = Gauge::new(
      "mirror_lag_seconds",
      "Seconds since the publication of the oldest generation not yet mirrored; 0 if none",
    )?;
    registry.register(Box::new(lag_seconds.clone()))?;
    Ok(Self {
      generation: gauge("mirror_generation", "The last mirrored generation")?,
      lag_seconds,
      lag_generations: gauge(
        "mirror_lag_generations",
        "Published generations not yet mirrored",
      )?,
      indexed: counter("mirror_indexed_total", "Documents indexed into OpenSearch")?,
      deleted: counter("mirror_deleted_total", "Documents deleted from OpenSearch")?,
      rejected: counter(
        "mirror_rejected_total",
        "Documents OpenSearch refused for good and the mirror skipped",
      )?,
      reconciles: counter("mirror_reconcile_total", "Id reconciliations run")?,
      held_dropped: counter(
        "mirror_held_dropped_total",
        "Times the held generations were given up after OpenSearch kept failing",
      )?,
      bulk_errors: counter(
        "mirror_bulk_errors_total",
        "Bulk requests that failed or had items to retry",
      )?,
      opensearch_up: gauge(
        "mirror_opensearch_up",
        "1 if the last OpenSearch request was answered",
      )?,
      registry,
    })
  }

  /// Count a document skipped for good, and say which and why.
  pub fn reject(&self, id: &str, reason: &str) {
    self.rejected.inc();
    tracing::warn!(id, reason = %unquoted(reason), "document skipped");
  }

  pub fn encode(&self) -> Result<String, prometheus::Error> {
    TextEncoder::new().encode_to_string(&self.registry.gather())
  }
}

/// A rejection reason up to the first quoted part, which may be a piece of the content.
fn unquoted(reason: &str) -> String {
  let end = reason.find(['\'', '[']).unwrap_or(reason.len());
  let kind_end = reason.find(':').map_or(0, |colon| colon + 1);
  reason[..end.max(kind_end)].chars().take(300).collect()
}

/// Serve `GET /metrics` on `address` from a thread of its own, so a scrape is answered while the
/// mirror reads the index. Returns the bound address.
pub(crate) fn listen(address: SocketAddr, metrics: Arc<Metrics>) -> io::Result<SocketAddr> {
  let listener = TcpListener::bind(address)?;
  let bound = listener.local_addr()?;
  thread::Builder::new()
    .name("mirror-metrics".into())
    .spawn(move || {
      for stream in listener.incoming() {
        match stream {
          Ok(stream) => {
            // A scraper that went away is not the mirror's problem.
            let _ = answer(stream, &metrics);
          }
          Err(_) => thread::sleep(Duration::from_millis(100)),
        }
      }
    })?;
  Ok(bound)
}

fn answer(mut stream: TcpStream, metrics: &Metrics) -> io::Result<()> {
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
    match metrics.encode() {
      Ok(body) => ("200 OK", body),
      Err(_) => ("500 Internal Server Error", String::new()),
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

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn rejection_reasons_are_logged_without_quoted_content() {
    let reason =
      "mapper_parsing_exception: failed to parse field [content] of type [text]. Preview: 'secret'";
    assert_eq!(
      unquoted(reason),
      "mapper_parsing_exception: failed to parse field "
    );
    let term = "illegal_argument_exception: immense term, prefix is: '[115, 101]...'";
    assert_eq!(
      unquoted(term),
      "illegal_argument_exception: immense term, prefix is: "
    );
    assert_eq!(unquoted("x_exception: plain"), "x_exception: plain");
  }

  #[test]
  fn metrics_are_served_under_their_contract_names() {
    let metrics = Arc::new(Metrics::new().unwrap());
    metrics.indexed.inc_by(3);
    let address = listen("127.0.0.1:0".parse().unwrap(), Arc::clone(&metrics)).unwrap();
    let get = |path: &str| {
      let mut stream = TcpStream::connect(address).unwrap();
      write!(stream, "GET {path} HTTP/1.0\r\nHost: mirror\r\n\r\n").unwrap();
      let mut response = String::new();
      stream.read_to_string(&mut response).unwrap();
      response
    };
    let response = get("/metrics");
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert!(response.contains("\nargus_mirror_indexed_total 3\n"));
    for name in [
      "argus_mirror_generation",
      "argus_mirror_lag_seconds",
      "argus_mirror_lag_generations",
      "argus_mirror_deleted_total",
      "argus_mirror_rejected_total",
      "argus_mirror_reconcile_total",
      "argus_mirror_held_dropped_total",
      "argus_mirror_bulk_errors_total",
      "argus_mirror_opensearch_up",
    ] {
      assert!(response.contains(&format!("\n{name} 0\n")), "{name}");
    }
    assert!(get("/").starts_with("HTTP/1.1 404 "));
  }
}
