//! Fixed binary encodings of the schema 2 tables (docs/history/schema2.md). Numbers are big-endian, so the
//! byte order of a key is its logical order and a range of keys is a range read.

use argus_nostr::{Address, EventId, Pubkey};

use crate::Error;

/// `tomb_id`: target ID (32) + signer (32).
pub(crate) fn id_key(id: EventId, signer: Pubkey) -> [u8; 64] {
  let mut key = [0; 64];
  key[..32].copy_from_slice(id.as_bytes());
  key[32..].copy_from_slice(signer.as_bytes());
  key
}

pub(crate) fn decode_id_key(key: &[u8]) -> Result<(EventId, Pubkey), Error> {
  let key: &[u8; 64] = key.try_into().map_err(|_| Error::Encoding)?;
  Ok((
    EventId::from_bytes(key[..32].try_into().expect("32 bytes")),
    Pubkey::from_bytes(key[32..].try_into().expect("32 bytes")),
  ))
}

/// `tomb_addr`: kind (2) + pubkey (32) + `d` identifier bytes. The signer is the pubkey of the
/// address: a deletion names only its own addresses (the rules ignore any other).
pub(crate) fn address_key(address: &Address) -> Vec<u8> {
  let identifier = address.identifier().as_bytes();
  let mut key = Vec::with_capacity(34 + identifier.len());
  key.extend_from_slice(&address.kind().to_be_bytes());
  key.extend_from_slice(address.pubkey().as_bytes());
  key.extend_from_slice(identifier);
  key
}

pub(crate) fn decode_address_key(key: &[u8]) -> Result<Address, Error> {
  if key.len() < 34 {
    return Err(Error::Encoding);
  }
  let kind = u16::from_be_bytes([key[0], key[1]]);
  let pubkey = Pubkey::from_bytes(key[2..34].try_into().expect("32 bytes"));
  let identifier = std::str::from_utf8(&key[34..]).map_err(|_| Error::Encoding)?;
  Address::new(kind, pubkey, identifier).ok_or(Error::Encoding)
}

/// `k5_seen`: source number (2) + `created_at` (8) + kind 5 ID (32), the order NEG wants.
pub(crate) const K5_KEY: usize = 42;

pub(crate) fn k5_key(source: u16, created_at: u64, id: EventId) -> [u8; K5_KEY] {
  let mut key = [0; K5_KEY];
  key[..2].copy_from_slice(&source.to_be_bytes());
  key[2..10].copy_from_slice(&created_at.to_be_bytes());
  key[10..].copy_from_slice(id.as_bytes());
  key
}

/// The first and the last possible key of `source` in `since..=until`.
pub(crate) fn k5_bounds(source: u16, since: u64, until: u64) -> ([u8; K5_KEY], [u8; K5_KEY]) {
  let mut last = k5_key(source, until, EventId::from_bytes([0xff; 32]));
  last[10..].fill(0xff);
  (k5_key(source, since, EventId::from_bytes([0; 32])), last)
}

pub(crate) fn decode_k5_key(key: &[u8]) -> Result<(u16, u64, EventId), Error> {
  let key: &[u8; K5_KEY] = key.try_into().map_err(|_| Error::Encoding)?;
  Ok((
    u16::from_be_bytes([key[0], key[1]]),
    u64::from_be_bytes(key[2..10].try_into().expect("8 bytes")),
    EventId::from_bytes(key[10..].try_into().expect("32 bytes")),
  ))
}

/// The value of a `k5_seen` row: the last receipt of that kind 5 event from that source, with the
/// meaning `source_receipt` has for a post. The reconciliation compares `generation` with its basis
/// so that a kind 5 received again after the snapshot is not removed (a race, see
/// `Writer::reconcile_removal`). A row recorded from the spool, or restored, has no receipt
/// (`generation` 0, which precedes every batch).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Kind5Receipt {
  pub generation: u64,
  pub acquisition_started_at: Option<u64>,
  pub relay_backfill: bool,
}

pub(crate) const RECEIPT_BYTES: usize = 17;

impl Kind5Receipt {
  pub(crate) fn encode(self) -> [u8; RECEIPT_BYTES] {
    let mut value = [0; RECEIPT_BYTES];
    value[..8].copy_from_slice(&self.generation.to_be_bytes());
    value[8] = u8::from(self.acquisition_started_at.is_some()) | u8::from(self.relay_backfill) << 1;
    value[9..].copy_from_slice(&self.acquisition_started_at.unwrap_or(0).to_be_bytes());
    value
  }

  pub(crate) fn decode(value: &[u8]) -> Result<Self, Error> {
    let value: &[u8; RECEIPT_BYTES] = value.try_into().map_err(|_| Error::Encoding)?;
    let flags = value[8];
    if flags > 0b11 {
      return Err(Error::Encoding);
    }
    Ok(Self {
      generation: u64::from_be_bytes(value[..8].try_into().expect("8 bytes")),
      acquisition_started_at: (flags & 1 != 0)
        .then(|| u64::from_be_bytes(value[9..].try_into().expect("8 bytes"))),
      relay_backfill: flags & 0b10 != 0,
    })
  }
}

/// The kind 5 history of one source (`k5_history`): `low` is the cursor of the history walk
/// (every kind 5 created at or after it is recorded), `done` opens the startup fence.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Kind5History {
  pub low: Option<u64>,
  pub done: bool,
}

impl Kind5History {
  pub(crate) fn encode(self) -> [u8; 9] {
    let mut value = [0; 9];
    value[0] = u8::from(self.done) | u8::from(self.low.is_some()) << 1;
    value[1..].copy_from_slice(&self.low.unwrap_or(0).to_be_bytes());
    value
  }

  pub(crate) fn decode(value: &[u8]) -> Result<Self, Error> {
    let value: &[u8; 9] = value.try_into().map_err(|_| Error::Encoding)?;
    if value[0] > 0b11 {
      return Err(Error::Encoding);
    }
    Ok(Self {
      done: value[0] & 1 != 0,
      low: (value[0] & 0b10 != 0).then(|| u64::from_be_bytes(value[1..].try_into().expect("8"))),
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn keys_round_trip_and_sort_in_logical_order() {
    let id = EventId::from_bytes([3; 32]);
    let signer = Pubkey::from_bytes([4; 32]);
    assert_eq!(decode_id_key(&id_key(id, signer)).unwrap(), (id, signer));
    for wire in [
      format!("0:{}:", signer.to_hex()),
      format!("30023:{}:a:b", signer.to_hex()),
    ] {
      let address: Address = wire.parse().unwrap();
      assert_eq!(decode_address_key(&address_key(&address)).unwrap(), address);
    }
    let a = k5_key(1, 255, EventId::from_bytes([9; 32]));
    let b = k5_key(1, 256, EventId::from_bytes([0; 32]));
    let c = k5_key(2, 0, EventId::from_bytes([0; 32]));
    assert!(a < b && b < c);
    assert_eq!(
      decode_k5_key(&b).unwrap(),
      (1, 256, EventId::from_bytes([0; 32]))
    );
    let (low, high) = k5_bounds(1, 255, 256);
    assert!(low <= a && b <= high && high < c);
    for receipt in [
      Kind5Receipt::default(),
      Kind5Receipt {
        generation: 7,
        acquisition_started_at: Some(9),
        relay_backfill: true,
      },
      Kind5Receipt {
        generation: u64::MAX,
        acquisition_started_at: Some(0),
        relay_backfill: false,
      },
    ] {
      assert_eq!(Kind5Receipt::decode(&receipt.encode()).unwrap(), receipt);
    }
    for history in [
      Kind5History::default(),
      Kind5History {
        low: Some(0),
        done: true,
      },
    ] {
      assert_eq!(Kind5History::decode(&history.encode()).unwrap(), history);
    }
    assert!(Kind5Receipt::decode(&[0; 16]).is_err());
    assert!(decode_address_key(&[0; 33]).is_err());
  }
}
