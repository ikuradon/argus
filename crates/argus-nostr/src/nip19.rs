use bech32::{Bech32, primitives::decode::CheckedHrpstring};

use crate::{Address, EventId, Pubkey, Sensitive};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Pointer {
  Npub(Pubkey),
  Note(EventId),
  Profile {
    pubkey: Pubkey,
    relays: Vec<Sensitive<String>>,
  },
  Event {
    id: EventId,
    relays: Vec<Sensitive<String>>,
    author: Option<Pubkey>,
    kind: Option<u32>,
  },
  Address {
    address: Address,
    relays: Vec<Sensitive<String>>,
  },
}

#[derive(Debug, thiserror::Error)]
#[error("invalid NIP-19 pointer")]
pub struct PointerError;

impl std::str::FromStr for Pointer {
  type Err = PointerError;

  fn from_str(value: &str) -> Result<Self, Self::Err> {
    let checked = CheckedHrpstring::new::<Bech32>(value).map_err(|_| PointerError)?;
    let bit_count = checked.fe32_iter().count() * 5;
    let padding = bit_count % 8;
    if padding > 4
      || checked
        .fe32_iter()
        .last()
        .is_some_and(|v| u8::from(v) & ((1 << padding) - 1) != 0)
    {
      return Err(PointerError);
    }

    let data: Vec<_> = checked.byte_iter().collect();
    match checked.hrp().as_str() {
      "npub" => Ok(Self::Npub(Pubkey::from_bytes(array(&data)?))),
      "note" => Ok(Self::Note(EventId::from_bytes(array(&data)?))),
      "nprofile" | "nevent" => {
        let profile = checked.hrp().as_str() == "nprofile";
        let mut remaining = data.as_slice();
        let mut special = None;
        let mut relays = Vec::new();
        let mut author = None;
        let mut kind = None;
        while !remaining.is_empty() {
          let [ty, len, rest @ ..] = remaining else {
            return Err(PointerError);
          };
          let (value, tail) = rest
            .split_at_checked(usize::from(*len))
            .ok_or(PointerError)?;
          remaining = tail;
          match *ty {
            0 => set_once(&mut special, array(value)?)?,
            1 => relays.push(Sensitive::new(
              String::from_utf8(value.to_vec()).map_err(|_| PointerError)?,
            )),
            2 if !profile => set_once(&mut author, Pubkey::from_bytes(array(value)?))?,
            3 if !profile => set_once(&mut kind, u32::from_be_bytes(array(value)?))?,
            _ => (),
          }
        }
        let special = special.ok_or(PointerError)?;
        if profile {
          Ok(Self::Profile {
            pubkey: Pubkey::from_bytes(special),
            relays,
          })
        } else {
          Ok(Self::Event {
            id: EventId::from_bytes(special),
            relays,
            author,
            kind,
          })
        }
      }
      "naddr" => {
        let mut remaining = data.as_slice();
        let (mut identifier, mut author, mut kind) = (None, None, None);
        let mut relays = Vec::new();
        while !remaining.is_empty() {
          let [ty, len, rest @ ..] = remaining else {
            return Err(PointerError);
          };
          let (value, tail) = rest
            .split_at_checked(usize::from(*len))
            .ok_or(PointerError)?;
          remaining = tail;
          let text = || String::from_utf8(value.to_vec()).map_err(|_| PointerError);
          match *ty {
            0 => set_once(&mut identifier, text()?)?,
            1 => relays.push(Sensitive::new(text()?)),
            2 => set_once(&mut author, Pubkey::from_bytes(array(value)?))?,
            3 => set_once(&mut kind, u32::from_be_bytes(array(value)?))?,
            _ => (),
          }
        }
        let kind = kind
          .and_then(|kind| u16::try_from(kind).ok())
          .ok_or(PointerError)?;
        let address = Address::new(
          kind,
          author.ok_or(PointerError)?,
          &identifier.ok_or(PointerError)?,
        )
        .ok_or(PointerError)?;
        Ok(Self::Address { address, relays })
      }
      _ => Err(PointerError),
    }
  }
}

fn array<const N: usize>(value: &[u8]) -> Result<[u8; N], PointerError> {
  value.try_into().map_err(|_| PointerError)
}

fn set_once<T>(slot: &mut Option<T>, value: T) -> Result<(), PointerError> {
  if slot.replace(value).is_some() {
    return Err(PointerError);
  }
  Ok(())
}
