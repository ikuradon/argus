use std::{
  collections::HashSet,
  env,
  net::TcpStream,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use negentropy::{Id, Negentropy, NegentropyStorageVector};
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tungstenite::{Message, WebSocket, client};

type Socket = WebSocket<TcpStream>;

fn connect(port: u16) -> Result<Socket> {
  let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
  let socket = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
  socket.set_read_timeout(Some(Duration::from_secs(10)))?;
  socket.set_write_timeout(Some(Duration::from_secs(10)))?;
  socket.set_nodelay(true)?;
  client(format!("ws://127.0.0.1:{port}"), socket)
    .map(|(ws, _)| ws)
    .map_err(|_| anyhow::anyhow!("local WebSocket handshake failed"))
}

fn send(ws: &mut Socket, value: Value) -> Result<usize> {
  let message = value.to_string();
  let len = message.len();
  ws.send(Message::text(message))?;
  Ok(len)
}

fn recv(ws: &mut Socket) -> Result<(Value, usize)> {
  loop {
    match ws.read()? {
      Message::Text(s) => {
        let value = serde_json::from_str(&s).map_err(|_| anyhow::anyhow!("invalid wire JSON"))?;
        return Ok((value, s.len()));
      }
      Message::Close(_) => bail!("connection closed"),
      _ => {}
    }
  }
}

fn wait_for(ws: &mut Socket, kind: &str, tag: &str) -> Result<(Value, usize)> {
  for _ in 0..600 {
    let (frame, len) = recv(ws)?;
    if frame[0] == kind && frame[1] == tag {
      return Ok((frame, len));
    }
    ensure!(
      frame[0] == "AUTH",
      "unexpected response type while waiting for {kind}"
    );
  }
  bail!("missing response {kind}")
}

fn event(key: &Keypair, now: u64, i: usize) -> Value {
  let pubkey = key.x_only_public_key().0.to_string();
  let content = format!("local fixture {i}");
  let id: [u8; 32] = Sha256::digest(
    json!([0, &pubkey, now, 1, [], &content])
      .to_string()
      .as_bytes(),
  )
  .into();
  let sig = Secp256k1::new().sign_schnorr_no_aux_rand(&id, key);
  json!({"id":hex::encode(id),"pubkey":pubkey,"created_at":now,"kind":1,"tags":[],"content":content,
        "sig":sig.to_string()})
}

fn publish(ws: &mut Socket, evt: &Value) -> Result<()> {
  send(ws, json!(["EVENT", evt]))?;
  let (ok, _) = wait_for(ws, "OK", evt["id"].as_str().context("event id")?)?;
  ensure!(ok[2] == true, "local fixture event rejected");
  Ok(())
}

fn as_id(id: &str) -> Result<Id> {
  Ok(Id::from_slice(&hex::decode(id)?)?)
}

fn negotiate(ws: &mut Socket, filter: &Value, now: u64, ids: &[String]) -> Result<Value> {
  let mut storage = NegentropyStorageVector::new();
  for id in &ids[..5] {
    storage.insert(now, as_id(id)?)?;
  }
  let ghost = Id::from_byte_array([42; 32]);
  storage.insert(now, ghost)?;
  storage.seal()?;
  let mut neg = Negentropy::owned(storage, 4096)?;
  let open = neg.initiate()?;
  let mut in_payload_sizes = vec![open.len()];
  let mut out_payload_sizes = vec![];
  let mut in_json_sizes = vec![send(
    ws,
    json!(["NEG-OPEN", "neg", filter, hex::encode(open)]),
  )?];
  let mut out_json_sizes = vec![];
  let (mut have, mut need) = (Vec::new(), Vec::new());
  for round in 1..=50 {
    let (frame, bytes) = wait_for(ws, "NEG-MSG", "neg")?;
    out_json_sizes.push(bytes);
    let payload = hex::decode(frame[2].as_str().context("NEG payload")?)?;
    out_payload_sizes.push(payload.len());
    if let Some(next) = neg.reconcile_with_ids(&payload, &mut have, &mut need)? {
      in_payload_sizes.push(next.len());
      in_json_sizes.push(send(ws, json!(["NEG-MSG", "neg", hex::encode(next)]))?);
    } else {
      send(ws, json!(["NEG-CLOSE", "neg"]))?;
      ensure!(have == vec![ghost], "client-only set");
      let expected = ids[5..500]
        .iter()
        .map(|id| as_id(id))
        .collect::<Result<HashSet<_>>>()?;
      ensure!(
        need.iter().copied().collect::<HashSet<_>>() == expected,
        "relay-minus-client set"
      );
      ensure!(need.len() == 495);
      return Ok(
        json!({"rounds":round,"client_only":have.len(),"relay_only":need.len(),
                "rust_frame_cap":4096,"configured_server_binary_frame_cap":500000,
                "client_payload_bytes":in_payload_sizes,"relay_payload_bytes":out_payload_sizes,
                "client_json_frame_bytes":in_json_sizes,"relay_json_frame_bytes":out_json_sizes}),
      );
    }
  }
  bail!("NEG did not converge")
}

fn req_ids(ws: &mut Socket, ids: &[String]) -> Result<Value> {
  let bytes = send(ws, json!(["REQ","ids",{"ids":ids,"limit":ids.len()}]))?;
  let mut received = HashSet::new();
  loop {
    let (frame, _) = recv(ws)?;
    if frame[0] == "AUTH" {
      continue;
    }
    ensure!(frame[1] == "ids", "unrelated fixture response");
    if frame[0] == "EOSE" {
      break;
    }
    ensure!(frame[0] == "EVENT");
    let id = frame[2]["id"].as_str().context("event ID")?;
    ensure!(ids.iter().any(|expected| expected == id));
    ensure!(received.insert(id.to_owned()));
  }
  ensure!(received.len() == ids.len().min(500));
  send(ws, json!(["CLOSE", "ids"]))?;
  Ok(json!({"requested":ids.len(),"returned":received.len(),"request_bytes":bytes,"eose":true}))
}

fn run(port: u16) -> Result<Value> {
  let t = Instant::now();
  let t0 = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() - 3 * 86400;
  let key = Keypair::from_secret_key(&Secp256k1::new(), &SecretKey::from_byte_array([7; 32])?);
  let mut writer = connect(port)?;
  let mut reader = connect(port)?;
  let mut ids = vec![];
  for i in 0..530 {
    let ev = event(&key, t0 + u64::from(i >= 500), i);
    publish(&mut writer, &ev)?;
    ids.push(ev["id"].as_str().context("fixture ID")?.to_owned());
  }

  let mut live = connect(port)?;
  send(&mut live, json!(["REQ","live",{"kinds":[1],"limit":0}]))?;
  wait_for(&mut live, "EOSE", "live")?;
  let age = 11 * 86400;
  let backdated = event(&key, t0 - age, 531);
  let live_send = Instant::now();
  publish(&mut writer, &backdated)?;
  let (incoming, _) = wait_for(&mut live, "EVENT", "live")?;
  ensure!(incoming[2]["id"] == backdated["id"]);
  let live_ms = live_send.elapsed().as_secs_f64() * 1_000.0;

  let window = json!({"kinds":[1],"since":t0,"until":t0});
  send(&mut reader, json!(["COUNT", "exact", &window]))?;
  let (exact, _) = wait_for(&mut reader, "COUNT", "exact")?;
  ensure!(exact[2]["count"] == 500 && exact[2].get("limited").is_none());
  let wide = json!({"kinds":[1]});
  send(&mut reader, json!(["COUNT", "wide", &wide]))?;
  let (limited, _) = wait_for(&mut reader, "COUNT", "wide")?;
  ensure!(limited[2]["count"] == 500 && limited[2]["limited"] == true);

  let neg = negotiate(&mut reader, &window, t0, &ids)?;
  let mut empty = NegentropyStorageVector::new();
  empty.seal()?;
  let mut empty = Negentropy::owned(empty, 4096)?;
  send(
    &mut reader,
    json!([
      "NEG-OPEN",
      "oversize",
      &wide,
      hex::encode(empty.initiate()?)
    ]),
  )?;
  let (over, _) = wait_for(&mut reader, "NEG-ERR", "oversize")?;
  ensure!(over[2] == "blocked: too many query results" && over[3] == 520);
  send(&mut reader, json!(["NEG-MSG", "unknown", "61"]))?;
  let (unknown, _) = wait_for(&mut reader, "NEG-ERR", "unknown")?;
  ensure!(unknown[2] == "closed: unknown subscription handle");
  send(&mut reader, json!(["NEG-OPEN", "invalid", &window, "61ff"]))?;
  let (invalid, _) = wait_for(&mut reader, "NEG-ERR", "invalid")?;
  ensure!(invalid[2] == "PROTOCOL-ERROR");

  let ids500 = req_ids(&mut reader, &ids[..500])?;
  let ids501 = req_ids(&mut reader, &ids[..501])?;
  Ok(
    json!({"fixture_events":531,"elapsed_ms":t.elapsed().as_secs_f64()*1000.0,
        "limit_zero":{"historic_event_delivered":true,"backdated_seconds_before_other_events":age,"delivery_ms":live_ms},
        "count":{"window":exact[2],"limited_window":limited[2]},"neg":neg,
        "neg_over_limit":{"response":over[2],"cap":over[3]},"neg_unknown":{"response":unknown[2]},
        "neg_malformed":{"response":invalid[2]},
        "req":[ids500,ids501]}),
  )
}

fn main() -> Result<()> {
  let port = env::args().nth(1).context("local relay port")?.parse()?;
  println!("{}", run(port)?);
  Ok(())
}
