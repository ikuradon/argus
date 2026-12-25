//! What of an event counts as a reaction (design §5.2). Pure: the lane that reads the sources
//! calls it, and nothing here logs.

use argus_nostr::{Address, Event, EventId};
use argus_proto::{Reaction, ReactionKind, ReactionTarget};
use secp256k1::{Secp256k1, VerifyOnly};

/// Reactions, reposts (also of other kinds than 1) and zap receipts.
pub(crate) const KINDS: [u16; 4] = [6, 7, 16, 9735];
/// The largest zap request read out of a receipt.
const ZAP_REQUEST_BYTES: usize = 64 * 1024;

/// The reaction `event` is, if it is a genuine one.
pub(crate) fn reaction(
  event: &Event,
  latest: u64,
  secp: &Secp256k1<VerifyOnly>,
) -> Option<Reaction> {
  if event.created_at > latest || event.verify(secp).is_err() {
    return None;
  }
  let mut created_at = event.created_at;
  let (kind, by, tags) = match event.kind {
    // A dislike is no like. Every other content, an emoji or nothing, is.
    7 if event.content.expose().trim() != "-" => (ReactionKind::Like, event.pubkey, event.clone()),
    6 | 16 => (ReactionKind::Repost, event.pubkey, event.clone()),
    9735 => {
      // The receipt is signed by the wallet service; the request inside it by the person.
      let request = event.tag_values("description").next()?;
      let request = Event::from_json(request.as_bytes(), ZAP_REQUEST_BYTES).ok()?;
      if request.kind != 9734 || request.verify(secp).is_err() {
        return None;
      }
      // Anyone can sign a new receipt for an old request, and the person may have vanished since.
      created_at = created_at.min(request.created_at);
      (ReactionKind::Zap, request.pubkey, request)
    }
    _ => return None,
  };
  Some(Reaction {
    id: event.id,
    by,
    created_at,
    kind,
    target: target(&tags)?,
  })
}

/// The last `e` tag, as NIP-25 has it (older clients put the whole thread before it); without one
/// the last `a` tag.
fn target(event: &Event) -> Option<ReactionTarget> {
  if let Some(id) = event.tag_values("e").last() {
    return id.parse::<EventId>().ok().map(ReactionTarget::Event);
  }
  event
    .tag_values("a")
    .last()?
    .parse::<Address>()
    .ok()
    .map(ReactionTarget::Address)
}

#[cfg(test)]
mod tests {
  use argus_nostr::{Pubkey, Sensitive, Signature};
  use secp256k1::{Keypair, SecretKey};

  use super::*;

  fn signed(key: u8, kind: u16, created_at: u64, tags: Vec<Vec<String>>) -> Event {
    let secp = Secp256k1::new();
    let keypair = Keypair::from_secret_key(&secp, &SecretKey::from_byte_array([key; 32]).unwrap());
    let mut event = Event {
      id: EventId::from_bytes([0; 32]),
      pubkey: Pubkey::from_bytes(keypair.x_only_public_key().0.serialize()),
      created_at,
      kind,
      tags,
      content: Sensitive::new(String::new()),
      sig: Signature::from_bytes([0; 64]),
    };
    event.id = event.compute_id();
    event.sig = Signature::from_bytes(
      secp
        .sign_schnorr_no_aux_rand(event.id.as_bytes(), &keypair)
        .to_byte_array(),
    );
    event
  }

  #[test]
  fn a_zap_is_as_old_as_its_request() {
    let secp = Secp256k1::verification_only();
    let post = vec!["e".to_owned(), "ab".repeat(32)];
    let receipt = |requested, received| {
      let request = signed(1, 9734, requested, vec![post.clone()]);
      let told = vec![
        "description".into(),
        serde_json::to_string(&request).unwrap(),
      ];
      (
        request.pubkey,
        signed(2, 9735, received, vec![post.clone(), told]),
      )
    };
    for (requested, received) in [(100, 900), (900, 100)] {
      let (person, event) = receipt(requested, received);
      let zap = reaction(&event, 1000, &secp).unwrap();
      assert_eq!((zap.by, zap.created_at), (person, 100));
    }
  }
}
