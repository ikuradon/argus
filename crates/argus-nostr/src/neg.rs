use crate::EventId;
use negentropy::{Error, FINGERPRINT_SIZE, ID_SIZE, Id, Negentropy, NegentropyStorageVector};

pub struct NegClient(Negentropy<'static, NegentropyStorageVector>);

pub struct NegRound {
  pub next: Option<Vec<u8>>,
  pub local_only: Vec<EventId>,
  pub remote_only: Vec<EventId>,
}

impl NegClient {
  pub fn new(
    items: impl IntoIterator<Item = (u64, EventId)>,
    frame_size_limit: u64,
  ) -> Result<Self, Error> {
    let mut storage = NegentropyStorageVector::new();
    for (created_at, id) in items {
      storage.insert(created_at, Id::from_byte_array(*id.as_bytes()))?;
    }
    storage.seal()?;
    Negentropy::owned(storage, frame_size_limit).map(Self)
  }

  pub fn start(&mut self) -> Result<Vec<u8>, Error> {
    self.0.initiate()
  }

  pub fn receive(&mut self, frame: &[u8]) -> Result<NegRound, Error> {
    validate_frame(frame)?;
    let mut local = Vec::new();
    let mut remote = Vec::new();
    let next = self.0.reconcile_with_ids(frame, &mut local, &mut remote)?;
    Ok(NegRound {
      next,
      local_only: local
        .into_iter()
        .map(|id| EventId::from_bytes(id.to_bytes()))
        .collect(),
      remote_only: remote
        .into_iter()
        .map(|id| EventId::from_bytes(id.to_bytes()))
        .collect(),
    })
  }
}

// 0.5.3 reads an exhausted varint as zero. Validate every required field
// before letting the reconciliation state interpret zero as Skip or no IDs.
fn validate_frame(frame: &[u8]) -> Result<(), Error> {
  let (&version, mut ranges) = frame.split_first().ok_or(Error::ProtocolVersionNotFound)?;
  if !(0x60..=0x6f).contains(&version) {
    return Err(Error::InvalidProtocolVersion);
  }
  if u64::from(version) != negentropy::PROTOCOL_VERSION {
    return Err(Error::UnsupportedProtocolVersion);
  }
  while !ranges.is_empty() {
    varint(&mut ranges)?; // Timestamp delta.
    let len = varint(&mut ranges)?;
    if len > ID_SIZE as u64 {
      return Err(Error::IdTooBig);
    }
    skip(&mut ranges, len as usize)?;
    match varint(&mut ranges)? {
      0 => (),
      1 => skip(&mut ranges, FINGERPRINT_SIZE)?,
      2 => {
        let count = varint(&mut ranges)?;
        if count > (ranges.len() / ID_SIZE) as u64 {
          return Err(Error::ParseEndsPrematurely);
        }
        skip(&mut ranges, count as usize * ID_SIZE)?;
      }
      _ => return Err(Error::BadRange),
    }
  }
  Ok(())
}

fn varint(input: &mut &[u8]) -> Result<u64, Error> {
  let mut value = 0u64;
  for _ in 0..10 {
    let (&byte, tail) = input.split_first().ok_or(Error::ParseEndsPrematurely)?;
    *input = tail;
    value = value.checked_mul(128).ok_or(Error::BadRange)? | u64::from(byte & 0x7f);
    if byte < 128 {
      return Ok(value);
    }
  }
  Err(Error::BadRange)
}

fn skip(input: &mut &[u8], len: usize) -> Result<(), Error> {
  *input = input.get(len..).ok_or(Error::ParseEndsPrematurely)?;
  Ok(())
}
