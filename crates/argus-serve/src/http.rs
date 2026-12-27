use std::{
  convert::Infallible,
  future::Future,
  net::SocketAddr,
  pin::Pin,
  sync::{Arc, Mutex},
  task::{Context, Poll},
  time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::Full;
use hyper::{
  Method, Request, Response, StatusCode, Version,
  body::{Bytes, Incoming},
  header,
  server::conn::http1,
  service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
  io::{AsyncRead, AsyncWrite, ReadBuf},
  net::{TcpListener, TcpStream},
  sync::{OwnedSemaphorePermit, Semaphore},
  time::timeout,
};
use tokio_tungstenite::tungstenite::handshake::server::create_response;

use crate::{
  Failure, Result, Server, api,
  input::{body_bytes, check_length, preflight},
  metrics::{Metrics, SearchTiming},
  resources::{Connection, Endpoint, HTTP_PAGE_CLASS_BYTES, SUBSCRIPTION_BYTES, WS_OUTPUT_BYTES},
  view::WORK,
  web, ws,
};

type Reply = Response<Full<Bytes>>;
const HTTP_MAX: Duration = Duration::from_secs(20);
const TIMEOUT: Failure = Failure::new(408, "request_timeout", "error: request timeout");
const NOT_FOUND: Failure = Failure::new(404, "not_found", "error: route not found");
const METHOD: Failure = Failure::new(405, "method_not_allowed", "error: method not allowed");
const UNSUPPORTED: Failure = Failure::new(
  415,
  "unsupported_media_type",
  "invalid: expected application/json",
);

const HTTP_LISTENER: Failure = Failure::new(
  400,
  "http_listener",
  "invalid: this listener only accepts HTTP",
);
const WEBSOCKET_REQUIRED: Failure = Failure::new(
  426,
  "websocket_required",
  "invalid: this listener requires a WebSocket upgrade",
);
const WS_OVERLOAD_TIMEOUT: Duration = Duration::from_secs(1);
const WS_OVERLOAD_REPLIES: usize = 8;

pub(crate) fn bind(addr: SocketAddr, buffer_bytes: u32) -> std::io::Result<TcpListener> {
  use socket2::{Domain, Protocol, Socket, Type};

  let listener = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
  listener.set_reuse_address(true)?;
  listener.set_recv_buffer_size(buffer_bytes as usize)?;
  listener.set_send_buffer_size(buffer_bytes as usize)?;
  listener.set_nonblocking(true)?;
  listener.bind(&addr.into())?;
  listener.listen(1024)?;
  verify_socket_buffers(&socket2::SockRef::from(&listener), buffer_bytes)?;
  TcpListener::from_std(listener.into())
}

fn verify_socket_buffers(socket: &socket2::SockRef<'_>, buffer_bytes: u32) -> std::io::Result<()> {
  // Linux includes bookkeeping in the returned limit. A lower clamp is safe.
  let maximum = 2 * buffer_bytes as usize;
  if !(1..=maximum).contains(&socket.recv_buffer_size()?)
    || !(1..=maximum).contains(&socket.send_buffer_size()?)
  {
    return Err(std::io::Error::other("unexpected TCP buffer limits"));
  }
  Ok(())
}

async fn accept<F>(
  mut attempt: impl FnMut() -> F,
  metrics: &Metrics,
  endpoint: &'static str,
) -> std::io::Result<(TcpStream, SocketAddr)>
where
  F: Future<Output = std::io::Result<(TcpStream, SocketAddr)>> + Send,
{
  let mut delay = Duration::from_millis(50);
  let mut logged = None::<Instant>;
  loop {
    match attempt().await {
      Ok(value) => return Ok(value),
      Err(error) if matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
        metrics.rejected(if error.raw_os_error() == Some(libc::EMFILE) {
          "accept_emfile"
        } else {
          "accept_enfile"
        });
        if logged.is_none_or(|last| last.elapsed() >= Duration::from_secs(5)) {
          tracing::warn!(
            endpoint,
            errno = error.raw_os_error(),
            "TCP accept out of descriptors"
          );
          logged = Some(Instant::now());
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(1));
      }
      Err(error) => return Err(error),
    }
  }
}

pub(crate) async fn listen(
  listener: TcpListener,
  server: Arc<Server>,
  endpoint: Endpoint,
) -> anyhow::Result<()> {
  let ws_overload = Arc::new(Semaphore::new(WS_OVERLOAD_REPLIES));
  let mut stop = server.drain.subscribe();
  let mut listener = Some(listener);
  loop {
    // After a stop request the listener is closed and this task idles until the process ends, so
    // that the other listeners of `run_server` are not torn down with it.
    let Some(open) = listener.as_ref() else {
      return std::future::pending::<anyhow::Result<()>>().await;
    };
    let accepted = tokio::select! {
      biased;
      () = crate::drain::stopped(&mut stop) => None,
      accepted = accept(
        || open.accept(),
        &server.metrics,
        match endpoint {
          Endpoint::Http => "http",
          Endpoint::Ws => "ws",
        },
      ) => Some(accepted?),
    };
    let Some((tcp, peer)) = accepted else {
      listener = None;
      continue;
    };
    if server.drain.stopping() {
      continue;
    }
    if verify_socket_buffers(
      &socket2::SockRef::from(&tcp),
      server.limits.config.socket_buffer_bytes,
    )
    .is_err()
    {
      server.metrics.rejected("accept_socket_buffer");
      continue;
    }
    let connection = match server.limits.connect(endpoint, peer.ip()) {
      Ok(connection) => connection,
      Err(error) => {
        server.metrics.rejected(error.code);
        if endpoint == Endpoint::Ws {
          server.metrics.ws_upgrade_rejected.inc();
          if let Ok(slot) = Arc::clone(&ws_overload).try_acquire_owned() {
            tokio::spawn(reject_ws_connection(tcp, slot));
          }
        }
        continue;
      }
    };
    let server = Arc::clone(&server);
    let guard = server.drain.guard();
    tokio::spawn(serve_connection(tcp, server, connection, guard));
  }
}

// This pool is local to the WS listener and only parses a header to return 503.
// It cannot open a session or consume HTTP admission.
async fn reject_ws_connection(tcp: TcpStream, _slot: OwnedSemaphorePermit) {
  let request = http1::Builder::new()
    .timer(TokioTimer::new())
    .header_read_timeout(WS_OVERLOAD_TIMEOUT)
    .keep_alive(false)
    .max_buf_size(16 * 1024)
    .serve_connection(
      TokioIo::new(tcp),
      service_fn(|_| std::future::ready(Ok::<_, Infallible>(failure(Failure::BUSY)))),
    );
  let _ = timeout(WS_OVERLOAD_TIMEOUT, request).await;
}

/// How long a connection that has not sent a request yet is kept once shutdown has begun, so that a
/// request already on the wire is still answered.
const IDLE_GRACE: Duration = Duration::from_millis(500);

async fn serve_connection(
  tcp: TcpStream,
  server: Arc<Server>,
  connection: Connection,
  _guard: crate::drain::Guard,
) {
  let tcp = Arc::new(tcp);
  let connection = Arc::new(Mutex::new(Some(connection)));
  let response = Arc::new(Mutex::new(Vec::new()));
  let writing = Arc::new(Mutex::new(None));
  let timing = Mutex::new(None);
  let requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let service = service_fn(|req| {
    requested.store(true, std::sync::atomic::Ordering::Release);
    let connection = Arc::clone(&connection);
    let permit = Arc::clone(&response);
    let server = Arc::clone(&server);
    let writing = Arc::clone(&writing);
    let timing = &timing;
    let tcp = Arc::clone(&tcp);
    async move {
      let result = route(req, &server, &connection, &permit, timing, &tcp).await;
      if result.as_ref().map_or(true, |reply| {
        reply.status() != StatusCode::SWITCHING_PROTOCOLS
      }) {
        *writing.lock().unwrap() = Some(Instant::now() + WORK);
      }
      Ok::<_, Infallible>(result.unwrap_or_else(failure))
    }
  });
  let mut request = Box::pin(
    http1::Builder::new()
      .timer(TokioTimer::new())
      .header_read_timeout(WORK)
      .keep_alive(false)
      .max_buf_size(16 * 1024)
      .serve_connection(
        TokioIo::new(HttpStream {
          tcp: Arc::clone(&tcp),
          writing: Arc::clone(&writing),
          timer: None,
        }),
        service,
      )
      .with_upgrades(),
  );
  let mut stop = server.drain.subscribe();
  let finished = timeout(HTTP_MAX, async {
    let mut stopping = false;
    loop {
      tokio::select! {
        result = request.as_mut() => return Some(result),
        () = crate::drain::stopped(&mut stop), if !stopping => {
          // Finish the request in progress and then close; do not wait for another one.
          stopping = true;
          request.as_mut().graceful_shutdown();
        }
        () = tokio::time::sleep(IDLE_GRACE), if stopping => {
          if !requested.load(std::sync::atomic::Ordering::Acquire) {
            return None;
          }
          // A request is being served: wait for it without another timer.
          return Some(request.as_mut().await);
        }
      }
    }
  })
  .await;
  drop(request);
  if let Ok(Some(Ok(()))) = finished
    && let Some(timing) = timing.into_inner().unwrap()
  {
    let batch = server.views.selected().ok().map(|view| view.batch);
    server.metrics.record_search(timing, batch);
  }
}

struct HttpStream {
  tcp: Arc<TcpStream>,
  writing: Arc<Mutex<Option<Instant>>>,
  timer: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl HttpStream {
  fn write_allowed(&mut self, cx: &mut Context<'_>) -> std::io::Result<()> {
    if self.timer.is_none()
      && let Some(deadline) = *self.writing.lock().unwrap()
    {
      self.timer = Some(Box::pin(tokio::time::sleep_until(deadline.into())));
    }
    if self
      .timer
      .as_mut()
      .is_some_and(|timer| timer.as_mut().poll(cx).is_ready())
    {
      return Err(std::io::ErrorKind::TimedOut.into());
    }
    Ok(())
  }
}

impl AsyncRead for HttpStream {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<std::io::Result<()>> {
    loop {
      std::task::ready!(self.tcp.poll_read_ready(cx))?;
      match self.tcp.try_read(buf.initialize_unfilled()) {
        Ok(count) => {
          buf.advance(count);
          return Poll::Ready(Ok(()));
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(error) => return Poll::Ready(Err(error)),
      }
    }
  }
}

impl AsyncWrite for HttpStream {
  fn poll_write(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &[u8],
  ) -> Poll<std::io::Result<usize>> {
    self.write_allowed(cx)?;
    loop {
      std::task::ready!(self.tcp.poll_write_ready(cx))?;
      match self.tcp.try_write(buf) {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        result => return Poll::Ready(result),
      }
    }
  }

  fn poll_write_vectored(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[std::io::IoSlice<'_>],
  ) -> Poll<std::io::Result<usize>> {
    self.write_allowed(cx)?;
    loop {
      std::task::ready!(self.tcp.poll_write_ready(cx))?;
      match self.tcp.try_write_vectored(bufs) {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        result => return Poll::Ready(result),
      }
    }
  }

  fn is_write_vectored(&self) -> bool {
    true
  }

  fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
    self.write_allowed(cx)?;
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
    Poll::Ready(Ok(()))
  }
}

async fn route(
  mut request: Request<Incoming>,
  server: &Arc<Server>,
  connection: &Arc<Mutex<Option<Connection>>>,
  response_permit: &Mutex<Vec<OwnedSemaphorePermit>>,
  search_timing: &Mutex<Option<SearchTiming>>,
  tcp: &TcpStream,
) -> Result<Reply> {
  let (ip, endpoint) = {
    let mut slot = connection.lock().unwrap();
    let checked = slot.as_mut().ok_or(Failure::UNAVAILABLE)?;
    let endpoint = checked.endpoint;
    let ip = checked.forwarded(request.headers()).inspect_err(|error| {
      server.metrics.rejected(error.code);
      if endpoint == Endpoint::Ws && error.status == 503 {
        server.metrics.ws_upgrade_rejected.inc();
      }
    })?;
    (ip, endpoint)
  };
  let upgrade = requested_upgrade(request.headers());
  let static_class = endpoint == Endpoint::Http && is_static(&request, upgrade);
  let charged = if static_class {
    server.limits.static_request(ip)
  } else {
    server.limits.request(ip)
  };
  if let Err(error) = charged {
    // WebUI refusals are counted under their own reason, apart from API refusals
    server.metrics.rejected(if static_class {
      "static_rate_limited"
    } else {
      error.code
    });
    return Err(error);
  }
  if static_class {
    let permit = Arc::clone(&server.limits.static_http)
      .try_acquire_owned()
      .map_err(|_| {
        server.metrics.rejected("static_busy");
        Failure::BUSY
      })?;
    response_permit.lock().unwrap().push(permit);
  }
  let path = request.uri().path();
  if endpoint == Endpoint::Ws {
    if !upgrade || path != "/" || request.method() != Method::GET {
      let mut reply = failure(WEBSOCKET_REQUIRED);
      reply.headers_mut().insert(
        header::UPGRADE,
        header::HeaderValue::from_static("websocket"),
      );
      return Ok(reply);
    }
    if request.version() != Version::HTTP_11 || !websocket_key(request.headers()) {
      return Err(Failure::INVALID);
    }
    let mut builder = Request::builder()
      .method(Method::GET)
      .version(request.version())
      .uri(request.uri().clone());
    *builder.headers_mut().ok_or(Failure::INVALID)? = request.headers().clone();
    let handshake = create_response(&builder.body(()).map_err(|_| Failure::INVALID)?)
      .map_err(|_| Failure::INVALID)?;
    let backing = ws::CodecBacking::admit(&server.limits).inspect_err(|error| {
      server.metrics.ws_upgrade_rejected.inc();
      server.metrics.rejected(error.code);
    })?;
    let on_upgrade = hyper::upgrade::on(&mut request);
    let connection = connection
      .lock()
      .unwrap()
      .take()
      .ok_or(Failure::UNAVAILABLE)?;
    let server = Arc::clone(server);
    // Counted from here, while the connection's own guard is still alive, so that the drain never
    // sees a gap between the handshake and the session.
    let guard = server.drain.guard();
    tokio::spawn(async move {
      let _guard = guard;
      if let Ok(Ok(upgraded)) = timeout(WORK, on_upgrade).await {
        ws::serve(upgraded, server, connection, backing).await;
      }
    });
    return Ok(handshake.map(|_| Full::default()));
  }
  if upgrade {
    return Err(HTTP_LISTENER);
  }
  if path == "/" {
    return match *request.method() {
      Method::GET if nip11_accept(request.headers()) => Ok(nip11(server)),
      Method::GET => asset(server, path, request.uri().query(), request.headers()),
      Method::OPTIONS => Ok(cors(response(StatusCode::NO_CONTENT, None, Bytes::new()))),
      _ => Err(METHOD),
    };
  }
  if matches!(
    path,
    "/api/query/parse" | "/api/search" | "/api/aggregate" | "/api/topics"
  ) {
    if request.method() != Method::POST {
      return Err(METHOD);
    }
    let parse = path == "/api/query/parse";
    let aggregate = path == "/api/aggregate";
    let topics = path == "/api/topics";
    let request_permit = Arc::clone(&server.limits.http_requests)
      .try_acquire_owned()
      .map_err(|_| Failure::BUSY)?;
    response_permit.lock().unwrap().push(request_permit);
    if !json_content(request.headers()) {
      return Err(UNSUPPORTED);
    }
    check_length(request.headers(), api::MAX_BODY)?;
    let body_permit = server
      .limits
      .body
      .try_acquire()
      .map_err(|_| Failure::BUSY)?;
    let body = timeout(WORK, body_bytes(request.into_body(), api::MAX_BODY))
      .await
      .map_err(|_| TIMEOUT)??;
    preflight(&body)?;
    drop(body_permit);
    let started = Instant::now();
    let mut shape = crate::heavy::Shape::default();
    let result = async {
      if parse {
        return Ok(response(
          StatusCode::OK,
          Some("application/json"),
          api::parse(&body)?.into(),
        ));
      }
      if topics {
        let _activity = server.metrics.begin_http_search();
        return Ok(response(
          StatusCode::OK,
          Some("application/json"),
          api::topics(server, &body, ip).await?.into(),
        ));
      }
      if aggregate {
        let _activity = server.metrics.begin_http_search();
        return Ok(response(
          StatusCode::OK,
          Some("application/json"),
          api::aggregate(server, &body, &mut shape, ip).await?.into(),
        ));
      }

      let _activity = server.metrics.begin_http_search();
      let page = api::search(server, &body, &mut shape).await?;
      timeout(WORK, tcp.writable())
        .await
        .map_err(|_| TIMEOUT)?
        .map_err(|_| Failure::UNAVAILABLE)?;
      #[cfg(test)]
      {
        let gate = server.before_http_handoff.lock().unwrap().take();
        if let Some(gate) = gate {
          gate.stop().await;
        }
      }
      page
        .handoff(server, |bytes, permits, timing| {
          response_permit
            .lock()
            .unwrap()
            .extend(permits.into_iter().flatten());
          *search_timing.lock().unwrap() = Some(timing);
          response(StatusCode::OK, Some("application/json"), bytes.into())
        })
        .await
    }
    .await;
    server
      .metrics
      .query
      .observe(started.elapsed().as_secs_f64());
    server
      .metrics
      .query_result(result.as_ref().err().map_or("ok", |error| error.code));
    if !parse {
      server.metrics.finish_search(
        if topics {
          "topics"
        } else if aggregate {
          "aggregate"
        } else {
          "http"
        },
        &shape,
        started.elapsed(),
        result
          .as_ref()
          .err()
          .map(|error| (error.status, error.code)),
      );
    }
    return result;
  }
  // off: a route like any unknown one
  if path == "/api/stats"
    && let Some(stats) = &server.stats
  {
    if request.method() != Method::GET {
      return Err(METHOD);
    }
    return stats.reply(request.headers());
  }
  if matches!(path, "/api" | "/metrics")
    || path.starts_with("/api/")
    || (path == "/stats" && server.stats.is_none())
    || request.method() != Method::GET
  {
    return Err(NOT_FOUND);
  }
  asset(server, path, request.uri().query(), request.headers())
}

pub(crate) async fn metrics(listener: TcpListener, server: Arc<Server>) -> anyhow::Result<()> {
  let connections = Arc::new(Semaphore::new(8));
  loop {
    let (tcp, _) = accept(|| listener.accept(), &server.metrics, "metrics").await?;
    if verify_socket_buffers(
      &socket2::SockRef::from(&tcp),
      server.limits.config.socket_buffer_bytes,
    )
    .is_err()
    {
      server.metrics.rejected("accept_socket_buffer");
      continue;
    }
    let Ok(slot) = Arc::clone(&connections).try_acquire_owned() else {
      continue;
    };
    let server = Arc::clone(&server);
    tokio::spawn(async move {
      let _slot = slot;
      let render = service_fn(|req: Request<Incoming>| {
        let reply = if req.method() == Method::GET
          && req.uri().path() == "/metrics"
          && !requested_upgrade(req.headers())
        {
          server
            .metrics
            .max_total_subscriptions
            .set(server.limits.config.max_total_subscriptions as i64);
          server
            .metrics
            .reserved_live_subscriptions
            .set(server.limits.reserved_live_subscriptions() as i64);
          server
            .metrics
            .work
            .with_label_values(&["ws_backing_bytes"])
            .set(server.limits.ws_backing_bytes() as i64);
          let initial = &server.limits.background_queries;
          server
            .metrics
            .initial_worker_unhealthy
            .set(i64::from(initial.unhealthy()));
          server
            .metrics
            .initial_worker_stuck
            .set(initial.stuck_count() as i64);
          server.live.observe_park_age();
          server
            .metrics
            .search_available
            .set(i64::from(server.views.available()));
          let http_first =
            HTTP_PAGE_CLASS_BYTES - server.limits.http_first_output.available_permits();
          let http_cursor =
            HTTP_PAGE_CLASS_BYTES - server.limits.http_cursor_output.available_permits();
          let http = http_first + http_cursor;
          let ws = WS_OUTPUT_BYTES - server.limits.ws_output.available_permits();
          for (name, used) in [
            ("output_bytes", http + ws),
            ("http_output_bytes", http),
            ("http_first_output_bytes", http_first),
            ("http_cursor_output_bytes", http_cursor),
            ("ws_output_bytes", ws),
            ("initial_requests", server.limits.initial_count()),
            (
              "live_worker_stalled",
              usize::from(server.limits.live.stalled()),
            ),
            (
              "subscription_bytes",
              SUBSCRIPTION_BYTES - server.limits.subscription_memory.available_permits(),
            ),
          ] {
            server
              .metrics
              .work
              .with_label_values(&[name])
              .set(used as i64);
          }
          response(
            StatusCode::OK,
            Some("text/plain; version=0.0.4; charset=utf-8"),
            server.metrics.encode().into(),
          )
        } else {
          failure(NOT_FOUND)
        };
        std::future::ready(Ok::<_, Infallible>(reply))
      });
      let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(WORK)
        .keep_alive(false)
        .serve_connection(TokioIo::new(tcp), render);
      let _ = timeout(WORK * 2, connection).await;
    });
  }
}

const NOT_ACCEPTABLE: Failure = Failure::new(
  406,
  "not_acceptable",
  "invalid: no acceptable content coding",
);

/// Static WebUI requests are charged to their own per-client bucket and concurrency limit
/// (docs/history/s5-design.md §10.1). NIP-11, the APIs, `/metrics` and upgrades keep the API class.
fn is_static(request: &Request<Incoming>, upgrade: bool) -> bool {
  let path = request.uri().path();
  *request.method() == Method::GET
    && !upgrade
    && !(path == "/api" || path.starts_with("/api/") || path == "/metrics")
    && !(path == "/" && nip11_accept(request.headers()))
}

fn asset(
  server: &Server,
  path: &str,
  query: Option<&str>,
  headers: &hyper::HeaderMap,
) -> Result<Reply> {
  match web::serve(
    path,
    query,
    headers,
    server.limits.config.public_origin.as_deref(),
  ) {
    web::Served::Reply(reply) => Ok(reply),
    web::Served::NotFound => Err(NOT_FOUND),
    web::Served::NotAcceptable => Err(NOT_ACCEPTABLE),
  }
}

fn requested_upgrade(headers: &hyper::HeaderMap) -> bool {
  headers.contains_key(header::UPGRADE)
    || headers.contains_key(header::SEC_WEBSOCKET_KEY)
    || headers.get_all(header::CONNECTION).iter().any(|header| {
      header.to_str().ok().is_some_and(|header| {
        header
          .split(',')
          .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
      })
    })
}

fn websocket_key(headers: &hyper::HeaderMap) -> bool {
  let all = headers.get_all(header::SEC_WEBSOCKET_KEY);
  let mut values = all.iter();
  let Some(value) = values.next() else {
    return false;
  };
  values.next().is_none()
    && value.as_bytes().len() == 24
    && STANDARD
      .decode(value.as_bytes())
      .is_ok_and(|bytes| bytes.len() == 16)
}

fn nip11_accept(headers: &hyper::HeaderMap) -> bool {
  headers
    .get_all(header::ACCEPT)
    .iter()
    .filter_map(|value| value.to_str().ok())
    .flat_map(|value| value.split(','))
    .any(|media| {
      let mut pieces = media.split(';');
      let target = pieces
        .next()
        .is_some_and(|head| head.trim().eq_ignore_ascii_case("application/nostr+json"));
      let mut quality = None;
      for parameter in pieces {
        let Some((name, value)) = parameter.split_once('=') else {
          return false;
        };
        if name.trim().eq_ignore_ascii_case("q")
          && (quality.replace(value).is_some()
            || !value
              .trim()
              .parse::<f32>()
              .is_ok_and(|q| q > 0.0 && q <= 1.0))
        {
          return false;
        }
      }
      target
    })
}

fn json_content(headers: &hyper::HeaderMap) -> bool {
  let all = headers.get_all(header::CONTENT_TYPE);
  let mut fields = all.iter();
  let Some(value) = fields.next().and_then(|field| field.to_str().ok()) else {
    return false;
  };
  if fields.next().is_some() {
    return false;
  }
  let mut parts = value.split(';');
  if !parts
    .next()
    .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
  {
    return false;
  }
  let Some(parameter) = parts.next() else {
    return true;
  };
  parts.next().is_none()
    && parameter.split_once('=').is_some_and(|(name, value)| {
      let value = value.trim();
      let charset = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
      name.trim().eq_ignore_ascii_case("charset") && charset.eq_ignore_ascii_case("utf-8")
    })
}

const NIP11_DESCRIPTION: &str = "Read-only Nostr relay. Search is required in every REQ filter. A search in newest order (the default sort) keeps its subscription open after EOSE until CLOSE; relevance order, offset: pages and filters that all end with an until in the past end with CLOSED after EOSE; any CLOSED reason starting with \"live updates \" follows EOSE and means the search is complete. live:true is accepted and ignored. WebSocket lifetimes range from 90% to 100% of ws_max_lifetime. At expiry Argus sends close code 1001 without CLOSED subscription messages. Reconnect and resend REQ to resume.";

/// With an upstream relay (v3 §6) Argus is the entrance, not a read-only relay.
const NIP11_ENTRANCE: &str = "Nostr relay entrance. REQ and COUNT whose filters all carry search are answered by Argus (NIP-50); every other message, including EVENT, AUTH and REQ without search, is passed to the relay behind it. Search and other filters cannot be mixed in one REQ. The limitation figures describe search; passed messages follow the relay behind it, with at most max_subscriptions of its subscriptions per connection. A search in newest order (the default sort) keeps its subscription open after EOSE until CLOSE; relevance order, offset: pages and filters that all end with an until in the past end with CLOSED after EOSE; any CLOSED reason starting with \"live updates \" follows EOSE and means the search is complete. live:true is accepted and ignored. WebSocket lifetimes range from 90% to 100% of ws_max_lifetime. At expiry Argus sends close code 1001 without CLOSED subscription messages. Reconnect and resend REQ to resume.";

fn nip11(server: &Server) -> Reply {
  let config = &server.limits.config;
  let base = if server.upstream.is_some() {
    NIP11_ENTRANCE
  } else {
    NIP11_DESCRIPTION
  };
  let description = format!(
    "{base} Search results are newest first (created_at descending); add sort:relevance to the search to order them by relevance.{}{}",
    if config.feeds {
      " A named feed (kind 31890) is searched with feed:naddr1..."
    } else {
      ""
    },
    if config.lists {
      " in:naddr1... finds posts by the public members of a follow set (kind 30000) or starter pack (kind 39089)."
    } else {
      ""
    }
  );
  // one figure a client can rely on for either side
  let max_subscriptions = if server.upstream.is_some() {
    config
      .max_subscriptions
      .min(config.upstream_max_subscriptions)
  } else {
    config.max_subscriptions
  };
  let mut info = serde_json::json!({
      "name": "Argus",
      "description": description,
      "supported_nips": [1, 11, 40, 45, 50],
      "version": env!("CARGO_PKG_VERSION"),
      "limitation": {
          "max_limit": config.max_limit,
          "default_limit": config.default_limit,
          "max_subscriptions": max_subscriptions,
          "max_total_subscriptions": config.max_total_subscriptions,
          "max_subscriptions_per_ip": server.limits.subscriptions_per_ip,
          "search_live_opt_in": false,
          "reaction_counts": config.reaction_counts,
          "feeds": config.feeds,
          "lists": config.lists,
          "stats": server.stats.is_some(),
          "search_live_access": config.live_access,
          "subscription_memory_per_ip": config.subscription_memory_per_ip,
          "max_filters": config.max_filters,
          "max_message_length": config.max_message_length,
          "max_subid_length": config.max_subid_length,
          "http_connections": config.http_connections,
          "http_connections_per_ip": config.http_connections_per_ip,
          "ws_connections": config.ws_connections,
          "ws_connections_per_ip": config.ws_connections_per_ip,
          "ws_max_lifetime": config.ws_max_lifetime,
          "auth_required": false,
          "restricted_writes": true
      }
  });
  if server.upstream.is_some() {
    // writes go to the relay behind: its policy, not Argus's, decides them
    info["limitation"]
      .as_object_mut()
      .expect("limitation is an object")
      .remove("restricted_writes");
  }
  cors(response(
    StatusCode::OK,
    Some("application/nostr+json"),
    info.to_string().into(),
  ))
}

fn cors(mut response: Reply) -> Reply {
  let headers = response.headers_mut();
  headers.insert(header::VARY, "Accept".parse().unwrap());
  headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".parse().unwrap());
  headers.insert(
    header::ACCESS_CONTROL_ALLOW_HEADERS,
    "Accept, Content-Type".parse().unwrap(),
  );
  headers.insert(
    header::ACCESS_CONTROL_ALLOW_METHODS,
    "GET, OPTIONS".parse().unwrap(),
  );
  response
}

fn failure(error: Failure) -> Reply {
  let status = StatusCode::from_u16(error.status).expect("valid error status");
  let bytes = serde_json::to_vec(&error).expect("fixed error serializes");
  let mut reply = response(status, Some("application/json"), bytes.into());
  if status == StatusCode::TOO_MANY_REQUESTS {
    reply
      .headers_mut()
      .insert(header::RETRY_AFTER, "1".parse().unwrap());
  }
  reply
}

fn response(status: StatusCode, media: Option<&'static str>, bytes: Bytes) -> Reply {
  let mut builder = Response::builder()
    .status(status)
    .header(header::CACHE_CONTROL, "no-store");
  if let Some(media) = media {
    builder = builder.header(header::CONTENT_TYPE, media);
  }
  builder
    .body(Full::new(bytes))
    .expect("fixed HTTP headers are valid")
}

pub(crate) fn bound(addr: SocketAddr, ws: SocketAddr, metrics: SocketAddr) {
  tracing::info!(
    port = addr.port(),
    ws_port = ws.port(),
    metrics_port = metrics.port(),
    "Argus serve listening"
  );
}

#[cfg(test)]
mod limits_tests {
  use super::*;

  #[cfg(target_os = "linux")]
  #[tokio::test]
  async fn limits_accept_fd_recovers() {
    const CHILD: &str = "ARGUS_ACCEPT_FD_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
      let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "http::limits_tests::limits_accept_fd_recovers"])
        .env(CHILD, "1")
        .output()
        .unwrap();
      assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
      );
      assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
      return;
    }

    let listener = bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut established = TcpStream::connect(addr).await.unwrap();
    let (mut peer, _) = listener.accept().await.unwrap();
    let pending = TcpStream::connect(addr).await.unwrap();
    let metrics = Metrics::new().unwrap();

    // The limit and the /dev/null handles are local to this test process.
    let mut limit = libc::rlimit {
      rlim_cur: 0,
      rlim_max: 0,
    };
    assert_eq!(
      unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
      0
    );
    limit.rlim_cur = limit.rlim_cur.min(64);
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let mut handles = Vec::new();
    loop {
      match std::fs::File::open("/dev/null") {
        Ok(file) => handles.push(file),
        Err(error) => {
          assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
          break;
        }
      }
    }
    let release = async {
      use tokio::io::{AsyncReadExt, AsyncWriteExt};

      while !String::from_utf8(metrics.encode())
        .unwrap()
        .contains("argus_serve_rate_limited_total{reason=\"accept_emfile\"} ")
      {
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
      established.write_all(b"ok").await.unwrap();
      let mut bytes = [0; 2];
      peer.read_exact(&mut bytes).await.unwrap();
      assert_eq!(&bytes, b"ok");
      handles.pop().unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(2), async {
      tokio::join!(accept(|| listener.accept(), &metrics, "test"), release)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().1, pending.local_addr().unwrap());
  }

  #[tokio::test]
  async fn limits_accept_enfile_recovers() {
    let listener = bind("127.0.0.1:0".parse().unwrap(), 65536).unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap())
      .await
      .unwrap();
    let metrics = Metrics::new().unwrap();
    let mut failures = 2u32;
    let started = Instant::now();
    let (_, addr) = timeout(
      Duration::from_secs(2),
      accept(
        || {
          let exhausted = failures > 0;
          failures = failures.saturating_sub(1);
          let listener = &listener;
          async move {
            if exhausted {
              Err(std::io::Error::from_raw_os_error(libc::ENFILE))
            } else {
              listener.accept().await
            }
          }
        },
        &metrics,
        "test",
      ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(150));
    assert_eq!(addr, peer.local_addr().unwrap());
    assert!(
      String::from_utf8(metrics.encode())
        .unwrap()
        .contains("argus_serve_rate_limited_total{reason=\"accept_enfile\"} 2\n")
    );
  }

  #[tokio::test]
  async fn limits_listen_socket_buffers() {
    for bytes in [32768, 65536] {
      let listener = bind("127.0.0.1:0".parse().unwrap(), bytes).unwrap();
      let listener_options = socket2::SockRef::from(&listener);
      let peer = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
      let (accepted, _) = listener.accept().await.unwrap();
      let accepted_options = socket2::SockRef::from(&accepted);
      assert_eq!(
        accepted_options.recv_buffer_size().unwrap(),
        listener_options.recv_buffer_size().unwrap()
      );
      assert_eq!(
        accepted_options.send_buffer_size().unwrap(),
        listener_options.send_buffer_size().unwrap()
      );
      verify_socket_buffers(&accepted_options, bytes).unwrap();
      drop(peer);
    }
  }
}
