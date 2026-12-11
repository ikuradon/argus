use std::{
  collections::BTreeMap,
  sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
  },
  time::Instant,
};

use argus_nostr::{EventId, Pubkey};
use argus_query::Nip05;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
  aead,
  rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
  Failure, Result,
  generation::{CURSOR, Generation},
  search::{Hit, RANK_VERSION},
};

const VERSION: u8 = 1;
const START_BYTES: usize = 16;
const NONCE_BYTES: usize = 12;
const HEADER: usize = 1 + START_BYTES + NONCE_BYTES;
const MAX_TOKEN: usize = 2_048;

pub(crate) const INVALID_CURSOR: Failure = Failure::new(400, "invalid_cursor", "invalid: cursor");
pub(crate) const CURSOR_EXPIRED: Failure =
  Failure::new(409, "cursor_expired", "error: cursor expired");
pub(crate) const GENERATION_UNAVAILABLE: Failure = Failure::new(
  409,
  "cursor_generation_unavailable",
  "error: cursor generation unavailable",
);

#[derive(Serialize, Deserialize)]
pub(crate) struct PageCursor {
  pub generation: Generation,
  pub evaluated: u64,
  pub keys: Vec<(Nip05, Pubkey)>,
  pub last_score: i64,
  pub last_id: EventId,
  pub depth: usize,
  #[serde(with = "fixed_time")]
  pub expires_ms: u64,
  pub rank_id: u64,
  pub rank: u8,
  pub query: [u8; 32],
}

// Reserve the same number of bytes before and after the publication point.
mod fixed_time {
  use serde::{Deserialize, Deserializer, Serializer};

  pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!("{value:016x}"))
  }

  pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<u64, D::Error> {
    let value = String::deserialize(de)?;
    if value.len() != 16 {
      return Err(serde::de::Error::custom("invalid cursor time"));
    }
    u64::from_str_radix(&value, 16).map_err(serde::de::Error::custom)
  }
}

pub(crate) struct Ranked {
  pub opened: Instant,
  pub hits: Vec<Hit>,
}

const MAX_RANK_CACHE: usize = 1024;

impl PageCursor {
  pub fn query_hash(canonical: &str) -> [u8; 32] {
    Sha256::digest(canonical.as_bytes()).into()
  }
}

pub(crate) struct CursorCodec {
  start: Instant,
  id: [u8; START_BYTES],
  key: aead::LessSafeKey,
  random: SystemRandom,
  next_rank: AtomicU64,
  ranks: Mutex<BTreeMap<u64, (u64, Arc<Ranked>)>>,
}

impl CursorCodec {
  pub fn new() -> anyhow::Result<Self> {
    let random = SystemRandom::new();
    let mut id = [0u8; START_BYTES];
    let mut key = [0u8; 32];
    let failed = |_| anyhow::anyhow!("could not initialize cursor encryption");
    random.fill(&mut id).map_err(failed)?;
    random.fill(&mut key).map_err(failed)?;
    let key = aead::LessSafeKey::new(
      aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &key).map_err(failed)?,
    );
    Ok(Self {
      start: Instant::now(),
      id,
      key,
      random,
      next_rank: AtomicU64::new(1),
      ranks: Mutex::default(),
    })
  }

  fn millis(&self, at: Instant) -> u64 {
    at.saturating_duration_since(self.start)
      .as_millis()
      .try_into()
      .unwrap_or(u64::MAX)
  }

  pub fn expires(&self, now: Instant) -> u64 {
    self.millis(now + CURSOR)
  }

  pub fn valid(&self, expires_ms: u64, now: Instant) -> bool {
    self.millis(now) < expires_ms
  }

  pub fn rank_id(&self) -> u64 {
    self.next_rank.fetch_add(1, Ordering::Relaxed)
  }

  pub fn remember(&self, id: u64, expires_ms: u64, ranked: Arc<Ranked>) {
    let mut entries = self.ranks.lock().unwrap();
    if entries.len() >= MAX_RANK_CACHE {
      entries.pop_first();
    }
    entries.insert(id, (expires_ms, ranked));
  }

  pub fn ranked(&self, page: &PageCursor) -> Option<Arc<Ranked>> {
    let mut entries = self.ranks.lock().unwrap();
    let now = self.millis(Instant::now());
    while entries
      .first_key_value()
      .is_some_and(|(_, (expires, _))| *expires <= now)
    {
      entries.pop_first();
    }
    let (expires, ranked) = entries.get(&page.rank_id)?;
    (*expires == page.expires_ms && *expires > now).then(|| Arc::clone(ranked))
  }

  pub fn decode(&self, value: &str, canonical: &str, now: Instant) -> Result<PageCursor> {
    if value.len() > MAX_TOKEN {
      return Err(INVALID_CURSOR);
    }
    let data = URL_SAFE_NO_PAD.decode(value).map_err(|_| INVALID_CURSOR)?;
    if data.len() <= HEADER + aead::MAX_TAG_LEN || data[0] != VERSION {
      return Err(INVALID_CURSOR);
    }
    if data[1..1 + START_BYTES] != self.id {
      return Err(CURSOR_EXPIRED);
    }
    let nonce = aead::Nonce::try_assume_unique_for_key(&data[1 + START_BYTES..HEADER])
      .map_err(|_| INVALID_CURSOR)?;
    let mut data = data;
    let (aad, ciphertext) = data.split_at_mut(HEADER);
    let payload = self
      .key
      .open_in_place(nonce, aead::Aad::from(aad), ciphertext)
      .map_err(|_| INVALID_CURSOR)?;
    let page: PageCursor = serde_json::from_slice(payload).map_err(|_| INVALID_CURSOR)?;
    if page.query != PageCursor::query_hash(canonical) || !(1..200).contains(&page.depth) {
      return Err(INVALID_CURSOR);
    }
    if !self.valid(page.expires_ms, now) {
      return Err(CURSOR_EXPIRED);
    }
    if page.rank != RANK_VERSION {
      return Err(GENERATION_UNAVAILABLE);
    }
    Ok(page)
  }

  pub fn encode(&self, page: &PageCursor) -> Result<String> {
    let mut nonce = [0u8; NONCE_BYTES];
    self
      .random
      .fill(&mut nonce)
      .map_err(|_| Failure::UNAVAILABLE)?;
    let mut data = Vec::from([VERSION]);
    data.extend_from_slice(&self.id);
    data.extend_from_slice(&nonce);
    let mut payload = serde_json::to_vec(page).map_err(|_| Failure::UNAVAILABLE)?;
    self
      .key
      .seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::from(&data),
        &mut payload,
      )
      .map_err(|_| Failure::UNAVAILABLE)?;
    data.extend_from_slice(&payload);
    let encoded = URL_SAFE_NO_PAD.encode(data);
    if encoded.len() > MAX_TOKEN {
      return Err(Failure::UNAVAILABLE);
    }
    Ok(encoded)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn cursor_authentication_query_and_restart_and_exact_expiry() {
    let codec = CursorCodec::new().unwrap();
    let start = codec.start + std::time::Duration::from_millis(25);
    let expires = start + CURSOR;
    let page = PageCursor {
      generation: Generation {
        store_id: Some("test".into()),
        batch: 4,
      },
      evaluated: 3,
      keys: Vec::new(),
      last_score: 5,
      last_id: EventId::from_bytes([42; 32]),
      depth: 199,
      expires_ms: codec.expires(start),
      rank_id: 1,
      rank: RANK_VERSION,
      query: PageCursor::query_hash("猫"),
    };
    let token = codec.encode(&page).unwrap();
    assert_eq!(
      codec
        .decode(&token, "猫", expires - std::time::Duration::from_millis(1))
        .unwrap()
        .depth,
      199
    );
    assert_eq!(
      codec.decode(&token, "猫", expires).err().unwrap().code,
      CURSOR_EXPIRED.code
    );
    assert_eq!(
      codec.decode(&token, "犬", start).err().unwrap().code,
      INVALID_CURSOR.code
    );
    assert_eq!(
      CursorCodec::new()
        .unwrap()
        .decode(&token, "猫", start)
        .err()
        .unwrap()
        .code,
      CURSOR_EXPIRED.code
    );
    let mut changed = URL_SAFE_NO_PAD.decode(token).unwrap();
    changed[HEADER] ^= 1;
    assert_eq!(
      codec
        .decode(&URL_SAFE_NO_PAD.encode(changed), "猫", start)
        .err()
        .unwrap()
        .code,
      INVALID_CURSOR.code
    );
    assert_eq!(
      codec
        .decode(&"a".repeat(MAX_TOKEN + 1), "猫", start)
        .err()
        .unwrap()
        .code,
      INVALID_CURSOR.code
    );
  }
}
