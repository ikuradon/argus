mod filter;
mod input;
mod neg;
mod nip19;
mod wire;

pub use filter::Filter;
pub use input::{DEFAULT_INPUT_BYTES, JsonInputError, decode_json, read_jsonl};
pub use neg::{NegClient, NegRound};
pub use nip19::Pointer;
pub use wire::{
  ClientMessage, Count, EventFrameHead, RelayInfo, RelayMessage, WireError, peek_event_frame,
};

use secp256k1::{Secp256k1, VerifyOnly, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
  fmt::{self, Write as _},
  str::FromStr,
};

#[derive(Clone, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sensitive<T>(T);

impl<T> Sensitive<T> {
  pub fn new(value: T) -> Self {
    Self(value)
  }

  pub fn expose(&self) -> &T {
    &self.0
  }
}

impl<T> fmt::Display for Sensitive<T> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("[redacted]")
  }
}

impl<T> fmt::Debug for Sensitive<T> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, f)
  }
}

pub type Content = Sensitive<String>;
pub type SearchTerm = Sensitive<String>;
pub type Npub = Sensitive<String>;

#[derive(Debug, thiserror::Error)]
#[error("invalid lowercase hexadecimal field")]
pub struct HexError;

macro_rules! hex_field {
    ($name:ident, $len:literal) => {
        #[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
        pub struct $name([u8; $len]);

        impl $name {
            pub const fn from_bytes(bytes: [u8; $len]) -> Self { Self(bytes) }
            pub const fn as_bytes(&self) -> &[u8; $len] { &self.0 }
            pub fn to_hex(&self) -> String { hex::encode(self.0) }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "([redacted])"))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("[redacted]")
            }
        }

        impl FromStr for $name {
            type Err = HexError;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                if !value.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
                    return Err(HexError);
                }
                let mut bytes = [0; $len];
                hex::decode_to_slice(value, &mut bytes).map_err(|_| HexError)?;
                Ok(Self(bytes))
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
                ser.serialize_str(&self.to_hex())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
                String::deserialize(de)?.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

hex_field!(EventId, 32);
hex_field!(Pubkey, 32);
hex_field!(Signature, 64);

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
  pub id: EventId,
  pub pubkey: Pubkey,
  pub created_at: u64,
  pub kind: u16,
  pub tags: Vec<Vec<String>>,
  pub content: Content,
  pub sig: Signature,
}

impl fmt::Debug for Event {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Event")
      .field("kind", &self.kind)
      .finish_non_exhaustive()
  }
}

impl Event {
  pub fn from_json(input: &[u8], max_bytes: usize) -> Result<Self, JsonInputError> {
    input::check_size(input, max_bytes)?;
    if input.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
      return Err(JsonInputError::Invalid);
    }
    decode_json(input, max_bytes)
  }

  pub fn tag_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
    self
      .tags
      .iter()
      .filter_map(move |tag| match tag.as_slice() {
        [key, value, ..] if key == name => Some(value.as_str()),
        _ => None,
      })
  }

  pub fn canonical_bytes(&self, form: IdForm) -> Vec<u8> {
    let mut output = format!(
      "[0,\"{}\",{},{},[",
      self.pubkey.to_hex(),
      self.created_at,
      self.kind
    );
    for (i, tag) in self.tags.iter().enumerate() {
      if i != 0 {
        output.push(',');
      }
      output.push('[');
      for (j, value) in tag.iter().enumerate() {
        if j != 0 {
          output.push(',');
        }
        write_string(&mut output, value, form);
      }
      output.push(']');
    }
    output.push_str("],");
    write_string(&mut output, self.content.expose(), form);
    output.push(']');
    output.into_bytes()
  }

  pub fn compute_id(&self) -> EventId {
    self.compute_id_with(IdForm::Tao)
  }

  pub fn compute_id_with(&self, form: IdForm) -> EventId {
    EventId::from_bytes(Sha256::digest(self.canonical_bytes(form)).into())
  }

  pub fn verify(&self, secp: &Secp256k1<VerifyOnly>) -> Result<IdForm, VerificationError> {
    let form = if self.compute_id() == self.id {
      IdForm::Tao
    } else if self.compute_id_with(IdForm::Nip01Literal) == self.id {
      IdForm::Nip01Literal
    } else {
      return Err(VerificationError::Id);
    };
    let pubkey = XOnlyPublicKey::from_byte_array(*self.pubkey.as_bytes())
      .map_err(|_| VerificationError::Signature)?;
    let sig = schnorr::Signature::from_byte_array(*self.sig.as_bytes());
    secp
      .verify_schnorr(&sig, self.id.as_bytes(), &pubkey)
      .map_err(|_| VerificationError::Signature)?;
    Ok(form)
  }

  pub fn address(&self) -> Option<Address> {
    match self.kind {
      0 | 3 | 10000..=19999 => Address::new(self.kind, self.pubkey, ""),
      30000..=39999 => Address::new(
        self.kind,
        self.pubkey,
        self.tag_values("d").next().unwrap_or(""),
      ),
      _ => None,
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdForm {
  Tao,
  Nip01Literal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum VerificationError {
  #[error("event ID mismatch")]
  Id,
  #[error("invalid event signature")]
  Signature,
}

fn write_string(output: &mut String, value: &str, form: IdForm) {
  output.push('"');
  for c in value.chars() {
    output.push_str(match c {
      '\n' => r"\n",
      '"' => r#"\""#,
      '\\' => r"\\",
      '\r' => r"\r",
      '\t' => r"\t",
      '\u{8}' => r"\b",
      '\u{c}' => r"\f",
      c if form == IdForm::Tao && (c < '\u{20}' || c == '\u{7f}') => {
        write!(output, "\\u{:04x}", u32::from(c)).expect("String writes are infallible");
        continue;
      }
      other => {
        output.push(other);
        continue;
      }
    });
  }
  output.push('"');
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Address {
  kind: u16,
  pubkey: Pubkey,
  identifier: Sensitive<String>,
}

impl Address {
  pub fn new(kind: u16, pubkey: Pubkey, identifier: &str) -> Option<Self> {
    match kind {
      0 | 3 | 10000..=19999 if identifier.is_empty() => (),
      30000..=39999 => (),
      _ => return None,
    }
    Some(Self {
      kind,
      pubkey,
      identifier: Sensitive::new(identifier.into()),
    })
  }

  pub fn pubkey(&self) -> Pubkey {
    self.pubkey
  }

  pub fn kind(&self) -> u16 {
    self.kind
  }

  /// The `d` identifier (empty for an ordinary replaceable kind). Event content: never log it.
  pub fn identifier(&self) -> &str {
    self.identifier.expose()
  }

  pub fn to_wire(&self) -> String {
    format!(
      "{}:{}:{}",
      self.kind,
      self.pubkey.to_hex(),
      self.identifier.expose()
    )
  }
}

#[derive(Debug, thiserror::Error)]
#[error("invalid replaceable event address")]
pub struct AddressError;

impl FromStr for Address {
  type Err = AddressError;
  fn from_str(value: &str) -> Result<Self, Self::Err> {
    let (kind, suffix) = value.split_once(':').ok_or(AddressError)?;
    if !kind.bytes().all(|c| c.is_ascii_digit()) {
      return Err(AddressError);
    }
    let kind = kind.parse().map_err(|_| AddressError)?;
    let (pubkey, identifier) = match suffix.split_once(':') {
      Some(pair) => pair,
      None if matches!(kind, 0 | 3 | 10000..=19999) => (suffix, ""),
      None => return Err(AddressError),
    };
    Self::new(kind, pubkey.parse().map_err(|_| AddressError)?, identifier).ok_or(AddressError)
  }
}

impl Serialize for Address {
  fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
    ser.serialize_str(&self.to_wire())
  }
}
impl<'de> Deserialize<'de> for Address {
  fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
    String::deserialize(de)?
      .parse()
      .map_err(serde::de::Error::custom)
  }
}
