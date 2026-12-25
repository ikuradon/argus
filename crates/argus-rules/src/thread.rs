//! What an event answers and mentions (NIP-10, NIP-22, NIP-28).

use std::collections::BTreeSet;

use argus_nostr::{Address, Event, EventId, Pubkey, Sensitive};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ThreadTags {
  /// Terms keep the lowercase tag prefix to preserve the reference type.
  pub root: BTreeSet<Sensitive<String>>,
  pub reply_to: BTreeSet<Sensitive<String>>,
  pub mention: BTreeSet<Sensitive<String>>,
}

pub fn thread_tags(event: &Event) -> ThreadTags {
  let mut out = ThreadTags::default();
  let mut positional = Vec::new();
  for tag in &event.tags {
    let [name, value, rest @ ..] = tag.as_slice() else {
      continue;
    };
    let reference = match name.as_str() {
      "p" | "P" => value.parse::<Pubkey>().ok().map(|p| p.to_hex()),
      "e" | "E" => value.parse::<EventId>().ok().map(|id| id.to_hex()),
      "a" | "A" => value.parse::<Address>().ok().map(|addr| addr.to_wire()),
      "i" | "I" if !value.is_empty() => Some(value.clone()),
      _ => None,
    };
    let Some(reference) =
      reference.map(|v| Sensitive::new(format!("{}:{v}", name.to_ascii_lowercase())))
    else {
      continue;
    };
    if name == "p" || (event.kind == 1111 && name == "P") {
      out.mention.insert(reference);
      continue;
    }
    match (event.kind, name.as_str()) {
      (1 | 42, "e") => match rest.get(1).map(String::as_str) {
        Some("root") => {
          out.root.insert(reference);
        }
        Some("reply") => {
          out.reply_to.insert(reference);
        }
        Some("mention") => {
          out.mention.insert(reference);
        }
        None | Some("") => positional.push(reference),
        _ => (),
      },
      (1111, "E" | "A" | "I") => {
        out.root.insert(reference);
      }
      (1111, "e" | "a" | "i") => {
        out.reply_to.insert(reference);
      }
      _ => (),
    }
  }
  if matches!(event.kind, 1 | 42) {
    if out.root.is_empty()
      && out.reply_to.is_empty()
      && let Some(first) = positional.first()
    {
      out.root.insert(first.clone());
      if let Some(last) = positional.last().filter(|_| positional.len() > 1) {
        out.reply_to.insert(last.clone());
      }
      if event.kind == 1 && positional.len() > 2 {
        out
          .mention
          .extend(positional[1..positional.len() - 1].iter().cloned());
      }
    }
    if event.kind == 1 && out.reply_to.is_empty() {
      out.reply_to.clone_from(&out.root);
    }
  }
  out
}
