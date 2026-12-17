use std::{
  collections::BTreeMap,
  net::{IpAddr, SocketAddr, ToSocketAddrs},
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};

use argus_nostr::Pubkey;
use argus_query::Nip05;
use http_body_util::Empty;
use hyper::{Request, StatusCode, body::Bytes, header};
use hyper_util::rt::TokioIo;
use ipnet::IpNet;
use serde::Deserialize;
use tokio::{
  net::TcpStream,
  sync::{Semaphore, watch},
  time::timeout,
};
use tokio_rustls::{
  TlsConnector,
  rustls::{ClientConfig, RootCertStore, pki_types::ServerName},
};

use crate::{
  Failure, Result,
  input::{body_bytes, check_length, preflight},
  search::Keys,
};

const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_BYTES: usize = 64 * 1024;
const CACHE_LIMIT: usize = 4096;
const UNRESOLVED: Failure = Failure::new(
  422,
  "nip05_unresolved",
  "invalid: NIP-05 could not be resolved",
);
const DNS_BUSY: Failure = Failure::new(503, "nip05_busy", "error: NIP-05 resolver busy");
const MAX_PENDING: usize = 8;
const MAX_WAITERS: usize = 128;

type Answer = Result<Option<Pubkey>>;

#[derive(Default)]
struct Cache {
  entries: BTreeMap<Nip05, (Instant, Option<Pubkey>)>,
  flights: BTreeMap<Nip05, watch::Receiver<Option<Answer>>>,
}

struct Inner {
  /// `[serve] nip05_deny_cidrs`: never connected to, like the reserved ranges.
  deny: Vec<IpNet>,
  cache: Mutex<Cache>,
  waiters: Semaphore,
  dns: Arc<Semaphore>,
  tls: TlsConnector,
}

#[derive(Clone)]
pub(crate) struct Nip05Resolver(Arc<Inner>);

/// `[serve] nip05_deny_cidrs`: each entry a prefix (`192.0.2.0/24`) or a single address. An
/// IPv4-mapped IPv6 entry is refused: answers in that form are never public, so it would match
/// nothing, and the IPv4 address it means would stay allowed.
pub(crate) fn deny_list(entries: &[String]) -> anyhow::Result<Vec<IpNet>> {
  let mapped: IpNet = "::ffff:0:0/96".parse().expect("constant");
  entries
    .iter()
    .map(|entry| {
      let net = entry
        .parse::<IpNet>()
        .or_else(|_| entry.parse::<IpAddr>().map(IpNet::from))
        .map(|net| net.trunc())
        .map_err(|_| anyhow::anyhow!("invalid serve nip05_deny_cidrs entry: {entry}"))?;
      anyhow::ensure!(
        !mapped.contains(&net),
        "serve nip05_deny_cidrs entry {entry} is IPv4-mapped: write the IPv4 address"
      );
      Ok(net)
    })
    .collect()
}

impl Nip05Resolver {
  pub fn new(deny: Vec<IpNet>) -> Self {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = ClientConfig::builder()
      .with_root_certificates(roots)
      .with_no_client_auth();
    Self(Arc::new(Inner {
      deny,
      cache: Mutex::default(),
      waiters: Semaphore::new(MAX_WAITERS),
      dns: Arc::new(Semaphore::new(MAX_PENDING)),
      tls: TlsConnector::from(Arc::new(tls)),
    }))
  }

  /// Answer `id` with `key` for an hour without fetching.
  #[cfg(test)]
  pub fn seed_for_test(&self, id: Nip05, key: Pubkey) {
    self
      .0
      .cache
      .lock()
      .unwrap()
      .entries
      .insert(id, (Instant::now() + Duration::from_secs(3600), Some(key)));
  }

  pub async fn keys(&self, ids: impl IntoIterator<Item = Nip05>) -> Result<Keys> {
    let mut keys = Keys::new();
    for id in ids {
      let key = self.resolve(&id).await?;
      keys.insert(id, key);
    }
    Ok(keys)
  }

  async fn resolve(&self, id: &Nip05) -> Result<Pubkey> {
    self
      .resolve_using(id, |resolver, id| async move { resolver.fetch(&id).await })
      .await
  }

  async fn resolve_using<F>(
    &self,
    id: &Nip05,
    fetch: impl FnOnce(Self, Nip05) -> F + Send + 'static,
  ) -> Result<Pubkey>
  where
    F: Future<Output = Answer> + Send + 'static,
  {
    let _waiting = self.0.waiters.try_acquire().map_err(|_| DNS_BUSY)?;
    let mut flight = {
      let mut cache = self.0.cache.lock().unwrap();
      let now = Instant::now();
      if let Some((until, value)) = cache.entries.get(id)
        && now < *until
      {
        return value.ok_or(UNRESOLVED);
      }
      if let Some(pending) = cache.flights.get(id) {
        pending.clone()
      } else {
        if cache.flights.len() >= MAX_PENDING {
          return Err(DNS_BUSY);
        }
        let (tx, rx) = watch::channel(None);
        cache.flights.insert(id.clone(), rx.clone());
        let this = self.clone();
        let id = id.clone();
        tokio::spawn(async move {
          let result = timeout(TIMEOUT, fetch(this.clone(), id.clone()))
            .await
            .unwrap_or(Err(UNRESOLVED));
          let mut cache = this.0.cache.lock().unwrap();
          if let Ok(value) = result {
            if cache.entries.len() >= CACHE_LIMIT
              && let Some(old) = cache
                .entries
                .iter()
                .min_by_key(|(_, (until, _))| *until)
                .map(|(id, _)| id.clone())
            {
              cache.entries.remove(&old);
            }
            let ttl = Duration::from_secs(if value.is_some() { 600 } else { 30 });
            cache
              .entries
              .insert(id.clone(), (Instant::now() + ttl, value));
          }
          tx.send_replace(Some(result));
          cache.flights.remove(&id);
        });
        rx
      }
    };
    let response = flight
      .wait_for(Option::is_some)
      .await
      .map_err(|_| UNRESOLVED)?;
    response
      .as_ref()
      .copied()
      .ok_or(UNRESOLVED)??
      .ok_or(UNRESOLVED)
  }

  async fn fetch(&self, id: &Nip05) -> Answer {
    let permit = Arc::clone(&self.0.dns)
      .try_acquire_owned()
      .map_err(|_| DNS_BUSY)?;
    let absolute = format!("{}.", id.domain);
    let resolver = self.clone();
    let candidates = tokio::task::spawn_blocking(move || {
      // The DNS permit outlives the caller if libc is still resolving.
      let _permit = permit;
      let answers = (absolute.as_str(), 443)
        .to_socket_addrs()
        .map_err(|_| UNRESOLVED)?;
      approved(answers, &resolver.0.deny)
    })
    .await
    .map_err(|_| UNRESOLVED)??;
    self.fetch_approved(id, candidates).await
  }

  async fn fetch_approved(&self, id: &Nip05, Approved(candidates): Approved) -> Answer {
    let mut stream = None;
    for addr in candidates {
      if let Ok(tcp) = TcpStream::connect(addr).await {
        if tcp.peer_addr().ok() != Some(addr) {
          return Err(UNRESOLVED);
        }
        stream = Some(tcp);
        break;
      }
    }
    let server = ServerName::try_from(id.domain.clone()).map_err(|_| UNRESOLVED)?;
    let tls = self
      .0
      .tls
      .connect(server, stream.ok_or(UNRESOLVED)?)
      .await
      .map_err(|_| UNRESOLVED)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
      .await
      .map_err(|_| UNRESOLVED)?;
    let driver = Driver(tokio::spawn(connection));
    let path = url::Url::parse_with_params(
      "https://version.invalid/.well-known/nostr.json",
      [("name", &id.name)],
    )
    .map_err(|_| UNRESOLVED)?;
    let request = Request::builder()
      .uri(format!(
        "{}?{}",
        path.path(),
        path.query().ok_or(UNRESOLVED)?
      ))
      .header(header::HOST, &id.domain)
      .header(header::ACCEPT_ENCODING, "identity")
      .header(header::CONNECTION, "close")
      .body(Empty::<Bytes>::new())
      .map_err(|_| UNRESOLVED)?;
    let response = sender.send_request(request).await.map_err(|_| UNRESOLVED)?;
    if response.status() != StatusCode::OK
      || response
        .headers()
        .get(header::CONTENT_ENCODING)
        .is_some_and(|value| value != "identity")
    {
      return Err(UNRESOLVED);
    }
    check_length(response.headers(), MAX_BYTES).map_err(|_| UNRESOLVED)?;
    let bytes = body_bytes(response.into_body(), MAX_BYTES)
      .await
      .map_err(|_| UNRESOLVED)?;
    drop(driver);
    decode_names(&bytes, &id.name)
  }
}

struct Driver(tokio::task::JoinHandle<std::result::Result<(), hyper::Error>>);

impl Drop for Driver {
  fn drop(&mut self) {
    self.0.abort();
  }
}

struct Approved(Vec<SocketAddr>);

/// The whole answer is refused when any address is not public or is on the deny list, so a name
/// cannot mix an allowed address with a refused one.
fn approved(answers: impl IntoIterator<Item = SocketAddr>, deny: &[IpNet]) -> Result<Approved> {
  let mut candidates = Vec::new();
  for addr in answers {
    if addr.port() != 443 || !public(addr.ip()) || deny.iter().any(|net| net.contains(&addr.ip())) {
      return Err(UNRESOLVED);
    }
    if !candidates.contains(&addr) {
      if candidates.len() >= 64 {
        return Err(UNRESOLVED);
      }
      candidates.push(addr);
    }
  }
  if candidates.is_empty() {
    return Err(UNRESOLVED);
  }
  Ok(Approved(candidates))
}

fn public(ip: IpAddr) -> bool {
  match ip {
    IpAddr::V4(ip) => !matches!(
      ip.octets(),
      [0 | 10 | 127 | 224..=255, ..]
        | [100, 64..=127, ..]
        | [169, 254, ..]
        | [172, 16..=31, ..]
        | [192, 0, 0 | 2, _]
        | [192, 88, 99, _]
        | [192, 168, ..]
        | [198, 18 | 19, ..]
        | [198, 51, 100, _]
        | [203, 0, 113, _]
    ),
    IpAddr::V6(ip) => {
      let segs = ip.segments();
      (0x2000..=0x3fff).contains(&segs[0])
        && !matches!(
          segs,
          [0x2001, 0..=0x01ff | 0x0db8, ..] | [0x2002, ..] | [0x3fff, 0..=0x0fff, ..]
        )
    }
  }
}

fn decode_names(bytes: &[u8], name: &str) -> Answer {
  #[derive(Deserialize)]
  struct Directory<'a> {
    #[serde(borrow)]
    names: BTreeMap<String, &'a serde_json::value::RawValue>,
  }
  preflight(bytes).map_err(|_| UNRESOLVED)?;
  let directory: Directory<'_> = serde_json::from_slice(bytes).map_err(|_| UNRESOLVED)?;
  directory
    .names
    .get(name)
    .map(|value| serde_json::from_str(value.get()).map_err(|_| UNRESOLVED))
    .transpose()
}

#[cfg(test)]
mod tests {
  use super::*;
  use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
  };
  use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer},
  };

  #[test]
  fn rejects_entire_non_public_or_mixed_answer() {
    for ip in [
      "127.0.0.1",
      "100.64.0.0",
      "10.0.0.1",
      "192.168.0.1",
      "169.254.169.254",
      "::ffff:8.8.8.8",
      "64:ff9b::808:808",
      "2002:808:808::",
      "fe80::1",
      "fc00::",
      "2001:db8::1",
      "3fff::1",
      "ff00::1",
    ] {
      let candidate = SocketAddr::new(ip.parse().unwrap(), 443);
      assert!(approved([candidate], &[]).is_err(), "{ip}");
      assert!(
        approved(["8.8.8.8:443".parse().unwrap(), candidate], &[]).is_err(),
        "{ip}"
      );
    }
    assert!(
      approved(
        [
          "8.8.8.8:443".parse().unwrap(),
          "[2606:4700::1111]:443".parse().unwrap()
        ],
        &[]
      )
      .is_ok()
    );
  }

  #[test]
  fn the_deny_list_refuses_listed_public_addresses_and_any_answer_that_contains_one() {
    let deny = deny_list(&[
      "8.8.4.4".into(),
      "1.1.1.0/24".into(),
      "2606:4700::/32".into(),
      // Host bits are ignored: the prefix counts.
      "9.9.9.9/16".into(),
    ])
    .unwrap();
    for ip in [
      "8.8.4.4",
      "1.1.1.1",
      "1.1.1.255",
      "2606:4700::1111",
      "9.9.1.1",
    ] {
      let candidate = SocketAddr::new(ip.parse().unwrap(), 443);
      assert!(approved([candidate], &deny).is_err(), "{ip}");
      assert!(
        approved(["8.8.8.8:443".parse().unwrap(), candidate], &deny).is_err(),
        "{ip}"
      );
    }
    for ip in ["8.8.8.8", "1.1.2.1", "2606:4701::1", "9.10.0.1"] {
      let candidate = SocketAddr::new(ip.parse().unwrap(), 443);
      assert!(approved([candidate], &deny).is_ok(), "{ip}");
    }
    assert!(deny_list(&[]).unwrap().is_empty());
    for bad in [
      "",
      "1.2.3.4/33",
      "example.com",
      "1.2.3",
      "::ffff:8.8.4.4",
      "::ffff:8.8.0.0/112",
    ] {
      assert!(deny_list(&[bad.into()]).is_err(), "{bad}");
    }
  }

  #[test]
  fn absent_names_and_invalid_values_are_distinct() {
    let key = "ab".repeat(32);
    assert_eq!(
      decode_names(format!(r#"{{"names":{{"a":"{key}"}}}}"#).as_bytes(), "a").unwrap(),
      Some(key.parse().unwrap())
    );
    assert_eq!(decode_names(br#"{"names":{"A":1}}"#, "a").unwrap(), None);
    assert!(decode_names(br#"{"names":{"a":1,"\u0061":2}}"#, "a").is_err());
    assert!(decode_names(br#"{"names":{"a":"zz"}}"#, "a").is_err());
  }

  #[tokio::test]
  async fn identical_misses_join_and_new_resolutions_use_the_expired_keys_replacement() {
    let resolver = Nip05Resolver::new(Vec::new());
    let id = Nip05 {
      name: "_".into(),
      domain: "cache.example".into(),
    };
    let first_key = Pubkey::from_bytes([1; 32]);
    let next_key = Pubkey::from_bytes([2; 32]);
    let (signal, started) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let first = tokio::spawn({
      let resolver = resolver.clone();
      let id = id.clone();
      async move {
        resolver
          .resolve_using(&id, move |_, _| async move {
            signal.send(()).unwrap();
            released.await.unwrap();
            Ok(Some(first_key))
          })
          .await
      }
    });
    timeout(TIMEOUT, started).await.unwrap().unwrap();
    let joining = tokio::spawn({
      let resolver = resolver.clone();
      let id = id.clone();
      async move {
        resolver
          .resolve_using(&id, move |_, _| async move {
            panic!("duplicate outbound request")
          })
          .await
      }
    });
    timeout(TIMEOUT, async {
      while resolver.0.waiters.available_permits() != MAX_WAITERS - 2 {
        tokio::task::yield_now().await;
      }
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    let held = first.await.unwrap().unwrap();
    assert_eq!(held, first_key);
    assert_eq!(joining.await.unwrap().unwrap(), first_key);
    resolver
      .0
      .cache
      .lock()
      .unwrap()
      .entries
      .get_mut(&id)
      .unwrap()
      .0 = Instant::now();
    let refreshed = resolver
      .resolve_using(&id, move |_, _| async move { Ok(Some(next_key)) })
      .await
      .unwrap();
    assert_ne!(held, refreshed);
    assert_eq!(refreshed, next_key);
  }

  #[tokio::test]
  async fn approved_socket_keeps_hostname_verification_and_refuses_redirects_and_large_streams() {
    let dns_name = "nip05.example";
    let rcgen::CertifiedKey { cert, signing_key } =
      rcgen::generate_simple_self_signed(vec![dns_name.into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
    let tls = ServerConfig::builder()
      .with_no_client_auth()
      .with_single_cert(vec![cert.der().clone()], key.into())
      .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    let client = ClientConfig::builder()
      .with_root_certificates(roots)
      .with_no_client_auth();
    let resolver = Nip05Resolver(Arc::new(Inner {
      deny: Vec::new(),
      cache: Mutex::default(),
      waiters: Semaphore::new(MAX_WAITERS),
      dns: Arc::new(Semaphore::new(MAX_PENDING)),
      tls: TlsConnector::from(Arc::new(client)),
    }));
    let accept = TlsAcceptor::from(Arc::new(tls));
    let key = "ab".repeat(32);
    let json = format!(r#"{{"names":{{"_":"{key}"}}}}"#);
    let happy = format!(
      "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
      json.len()
    );
    let redirect =
      "HTTP/1.1 302 Found\r\nLocation: https://elsewhere.invalid/\r\nContent-Length: 0\r\n\r\n"
        .into();
    let too_big = format!(
      "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10001\r\n{}\r\n0\r\n\r\n",
      "a".repeat(65537)
    );
    for (host, reply, expected) in [
      (dns_name, happy, Some(key.parse::<Pubkey>().unwrap())),
      (dns_name, redirect, None),
      (dns_name, too_big, None),
      ("wrong-host.example", String::new(), None),
    ] {
      let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
      let endpoint = listener.local_addr().unwrap();
      let accept = accept.clone();
      let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let handshake = accept.accept(tcp).await;
        if host != dns_name {
          assert!(handshake.is_err());
          return;
        }
        let mut stream = handshake.unwrap();
        assert_eq!(stream.get_ref().1.server_name(), Some(dns_name));
        let mut input = Vec::new();
        while !input.ends_with(b"\r\n\r\n") {
          assert!(input.len() < 1024);
          input.push(stream.read_u8().await.unwrap());
        }
        let request = String::from_utf8(input).unwrap();
        assert!(request.starts_with("GET /.well-known/nostr.json?name=_ HTTP/1.1\r\n"));
        assert!(request.contains("\r\nhost: nip05.example\r\n"));
        let _ = stream.write_all(reply.as_bytes()).await;
      });
      // Test only the transport after the separately tested IP validation.
      let id = Nip05 {
        name: "_".into(),
        domain: host.into(),
      };
      let response = timeout(
        TIMEOUT,
        resolver.fetch_approved(&id, Approved(vec![endpoint])),
      )
      .await
      .unwrap();
      if expected.is_some() {
        assert_eq!(response.unwrap(), expected);
      } else {
        assert_eq!(response.unwrap_err().code, UNRESOLVED.code);
      }
      timeout(TIMEOUT, server).await.unwrap().unwrap();
    }
  }
}
