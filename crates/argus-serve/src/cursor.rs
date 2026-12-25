use std::time::Instant;

use argus_nostr::{EventId, Pubkey};
use argus_query::Nip05;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
  aead,
  rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Failure, Result, view::CURSOR};

/// The cursor format ([`Cursor`]). 1 (of the first search engine) and 2 (without a
/// mandatory bound) are not accepted.
const VERSION: u8 = 3;
const START_BYTES: usize = 16;
const NONCE_BYTES: usize = 12;
const HEADER: usize = 1 + START_BYTES + NONCE_BYTES;
const MAX_TOKEN: usize = 2_048;

pub(crate) const INVALID_CURSOR: Failure = Failure::new(400, "invalid_cursor", "invalid: cursor");
pub(crate) const CURSOR_EXPIRED: Failure =
  Failure::new(409, "cursor_expired", "error: cursor expired");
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

/// The continuation of a search (cursor v3): the page after the last consumed hit in the
/// query's order, with the first page's evaluation time, resolved keys, expiry and bound P.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Cursor {
  /// [`Cursor::query_hash`] of the canonical query and the sort.
  pub query: [u8; 32],
  pub relevance: bool,
  pub evaluated: u64,
  pub keys: Vec<(Nip05, Pubkey)>,
  #[serde(with = "fixed_time")]
  pub expires_ms: u64,
  /// `origin_seq <= bound`: P of the first page.
  pub bound: u64,
  /// The sort key of the last consumed hit (emitted or dropped).
  pub score: Option<f64>,
  pub created_at: u64,
  pub id: EventId,
  /// The PIT of a relevance search, as a reference into serve's open PITs
  /// ([`crate::os::OsBackend::open_pit`]): PIT ids are long and the token is bounded.
  pub pit: Option<u64>,
  /// A hybrid search in its semantic phase: the `knn` hits already returned (design §7.2). The
  /// keyword key above is then of no use.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub semantic: Option<u16>,
}

impl Cursor {
  pub fn query_hash(canonical: &str, relevance: bool) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(canonical.as_bytes());
    hash.update([0, u8::from(relevance)]);
    hash.finalize().into()
  }
}

pub(crate) struct CursorCodec {
  start: Instant,
  id: [u8; START_BYTES],
  key: aead::LessSafeKey,
  random: SystemRandom,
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

  /// Open a sealed token of `version`: format and authentication only. The boot id is checked
  /// before the version, so a cursor of another version from before a restart (an upgrade or a
  /// rollback) is expired, not invalid.
  fn open(&self, value: &str, version: u8) -> Result<Vec<u8>> {
    if value.len() > MAX_TOKEN {
      return Err(INVALID_CURSOR);
    }
    let data = URL_SAFE_NO_PAD.decode(value).map_err(|_| INVALID_CURSOR)?;
    if data.len() <= HEADER + aead::MAX_TAG_LEN {
      return Err(INVALID_CURSOR);
    }
    if data[1..1 + START_BYTES] != self.id {
      return Err(CURSOR_EXPIRED);
    }
    if data[0] != version {
      return Err(INVALID_CURSOR);
    }
    let nonce = aead::Nonce::try_assume_unique_for_key(&data[1 + START_BYTES..HEADER])
      .map_err(|_| INVALID_CURSOR)?;
    let mut data = data;
    let (aad, ciphertext) = data.split_at_mut(HEADER);
    let payload = self
      .key
      .open_in_place(nonce, aead::Aad::from(aad), ciphertext)
      .map_err(|_| INVALID_CURSOR)?;
    Ok(payload.to_vec())
  }

  /// A cursor for `canonical` in the order `relevance`.
  pub fn decode(
    &self,
    value: &str,
    canonical: &str,
    relevance: bool,
    now: Instant,
  ) -> Result<Cursor> {
    let payload = self.open(value, VERSION)?;
    let page: Cursor = serde_json::from_slice(&payload).map_err(|_| INVALID_CURSOR)?;
    if page.query != Cursor::query_hash(canonical, relevance) || page.relevance != relevance {
      return Err(INVALID_CURSOR);
    }
    if !self.valid(page.expires_ms, now) {
      return Err(CURSOR_EXPIRED);
    }
    Ok(page)
  }

  fn seal(&self, version: u8, mut payload: Vec<u8>) -> Result<String> {
    let mut nonce = [0u8; NONCE_BYTES];
    self
      .random
      .fill(&mut nonce)
      .map_err(|_| Failure::UNAVAILABLE)?;
    let mut data = Vec::from([version]);
    data.extend_from_slice(&self.id);
    data.extend_from_slice(&nonce);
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

  pub fn encode(&self, page: &Cursor) -> Result<String> {
    self.seal(
      VERSION,
      serde_json::to_vec(page).map_err(|_| Failure::UNAVAILABLE)?,
    )
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn cursor(codec: &CursorCodec, pit: Option<u64>, keys: Vec<(Nip05, Pubkey)>) -> Cursor {
    Cursor {
      query: Cursor::query_hash("猫", pit.is_some()),
      relevance: pit.is_some(),
      evaluated: 1_765_000_000,
      keys,
      expires_ms: codec.expires(codec.start),
      bound: u64::MAX,
      score: pit.as_ref().map(|_| 1.234_567_890_123_456_7),
      created_at: u64::MAX,
      id: EventId::from_bytes([42; 32]),
      pit,
      semantic: None,
    }
  }

  #[test]
  fn cursor_round_trip_binds_query_and_sort_and_rejects_older_versions() {
    let codec = CursorCodec::new().unwrap();
    let now = codec.start;
    let pit = 7;
    let page = cursor(&codec, Some(pit), Vec::new());
    let token = codec.encode(&page).unwrap();
    let back = codec.decode(&token, "猫", true, now).unwrap();
    assert_eq!(back.score, page.score, "the score survives JSON exactly");
    assert_eq!((back.created_at, back.id), (page.created_at, page.id));
    assert_eq!((back.bound, back.pit), (page.bound, page.pit));
    for (query, relevance) in [("猫", false), ("犬", true)] {
      assert_eq!(
        codec
          .decode(&token, query, relevance, now)
          .err()
          .unwrap()
          .code,
        INVALID_CURSOR.code
      );
    }
    assert_eq!(
      codec
        .decode(&token, "猫", true, now + CURSOR)
        .err()
        .unwrap()
        .code,
      CURSOR_EXPIRED.code
    );
    assert_eq!(
      CursorCodec::new()
        .unwrap()
        .decode(&token, "猫", true, now)
        .err()
        .unwrap()
        .code,
      CURSOR_EXPIRED.code
    );
    // Cursors of the earlier versions are not accepted.
    for version in [1, 2] {
      let old = codec
        .seal(version, serde_json::to_vec(&page).unwrap())
        .unwrap();
      assert_eq!(
        codec.decode(&old, "猫", true, now).err().unwrap().code,
        INVALID_CURSOR.code
      );
    }
  }

  /// After a restart (an upgrade or a rollback), a cursor of an earlier version is expired: the
  /// boot id is checked first.
  #[test]
  fn a_cursor_of_another_version_from_before_a_restart_is_expired() {
    let before = CursorCodec::new().unwrap();
    let after = CursorCodec::new().unwrap();
    let now = after.start;
    let v2 = before.seal(2, b"{}".to_vec()).unwrap();
    assert_eq!(
      after.decode(&v2, "猫", true, now).err().unwrap().code,
      CURSOR_EXPIRED.code
    );
    assert_eq!(
      before.decode(&v2, "猫", true, now).err().unwrap().code,
      INVALID_CURSOR.code
    );
  }

  /// The largest cursor: two NIP-05 keys of the longest names and domains, a relevance key
  /// and a PIT reference (the PIT id itself stays in the process).
  #[test]
  fn cursor_with_a_pit_and_two_nip05_keys_fits_the_token_limit() {
    let codec = CursorCodec::new().unwrap();
    let label = "a".repeat(63);
    let domain = format!("{label}.{label}.{label}.{}.example", "b".repeat(53));
    assert_eq!(domain.len(), 253);
    let keys: Vec<_> = (0..2u8)
      .map(|n| {
        (
          Nip05 {
            name: format!("{}{n}", "n".repeat(63)),
            domain: domain.clone(),
          },
          Pubkey::from_bytes([n; 32]),
        )
      })
      .collect();
    let mut largest = 0;
    for pit in [None, Some(u64::MAX)] {
      let token = codec.encode(&cursor(&codec, pit, keys.clone())).unwrap();
      largest = largest.max(token.len());
    }
    assert!(largest <= MAX_TOKEN, "{largest}");
  }
}
