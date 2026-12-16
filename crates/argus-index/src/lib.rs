mod directory;
mod thread;

pub use directory::ReadOnly;
pub use thread::{ThreadTags, thread_tags};

use std::{
  collections::{BTreeMap, BTreeSet},
  path::{Path, PathBuf},
};

use argus_nostr::{Event, Filter, Pubkey, Sensitive};
use argus_proto::{Annotation, SourceId, SourcePosition, SpoolPosition};
use argus_rules::{DocumentSummary, IndexedEvent, expiration, is_indexed_kind};
use argus_text::{
  CJK, CjkTokenizer, JAPANESE, JapaneseTokenizer, Media, STANDARD, StandardTokenizer, contains_cjk,
  extract_features, normalize,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tantivy::{
  DocAddress, Index, IndexMeta, Searcher, TantivyError, Term, directory::MmapDirectory,
  index::SegmentComponent, schema::*,
};

pub const SCHEMA_VERSION: u64 = 3;
pub const INLINE_TAG_BYTES: usize = 256;

/// Tantivy's default document Debug prints user data as raw bytes.
pub struct IndexDocument(TantivyDocument);

impl std::fmt::Debug for IndexDocument {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("IndexDocument([redacted])")
  }
}

impl Document for IndexDocument {
  type Value<'a> = <TantivyDocument as Document>::Value<'a>;
  type FieldsValuesIter<'a> = <TantivyDocument as Document>::FieldsValuesIter<'a>;

  fn iter_fields_and_values(&self) -> Self::FieldsValuesIter<'_> {
    self.0.iter_fields_and_values()
  }

  fn into_tantivy_document(self) -> TantivyDocument {
    self.0
  }
}

impl tantivy::schema::document::DocumentDeserialize for IndexDocument {
  fn deserialize<'de, D>(
    deserializer: D,
  ) -> Result<Self, tantivy::schema::document::DeserializeError>
  where
    D: tantivy::schema::document::DocumentDeserializer<'de>,
  {
    TantivyDocument::deserialize(deserializer).map(Self)
  }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommitPayload {
  pub schema_version: u64,
  pub batch: u64,
  pub max_seq: u64,
  pub positions: BTreeMap<SourceId, SourcePosition>,
  #[serde(default)]
  pub spool: BTreeMap<SourceId, SpoolPosition>,
  #[serde(default)]
  pub store_id: Option<String>,
}

impl Default for CommitPayload {
  fn default() -> Self {
    Self {
      schema_version: SCHEMA_VERSION,
      batch: 0,
      max_seq: 0,
      positions: BTreeMap::new(),
      spool: BTreeMap::new(),
      store_id: None,
    }
  }
}

impl CommitPayload {
  pub fn read(index: &Index) -> tantivy::Result<Self> {
    let metas = index.load_metas()?;
    if metas.payload.is_none() && metas.segments.is_empty() {
      return Ok(Self::default());
    }
    let payload = metas
      .payload
      .and_then(|json| serde_json::from_str::<Self>(&json).ok())
      .filter(|payload| payload.schema_version == SCHEMA_VERSION)
      .ok_or_else(|| {
        TantivyError::SchemaError(
          "missing or unsupported Argus commit payload; rebuild the index".into(),
        )
      })?;
    Ok(payload)
  }
}

/// Components a reader needs, excluding transient docstores and the
/// nonexistent delete file of a segment without deletions.
pub fn required_files(meta: &IndexMeta) -> impl Iterator<Item = PathBuf> {
  meta.segments.iter().flat_map(|segment| {
    [
      SegmentComponent::Postings,
      SegmentComponent::Positions,
      SegmentComponent::Terms,
      SegmentComponent::Store,
      SegmentComponent::FastFields,
      SegmentComponent::FieldNorms,
    ]
    .into_iter()
    .chain(segment.has_deletes().then_some(SegmentComponent::Delete))
    .map(|component| segment.relative_path(component))
  })
}

#[derive(Clone)]
pub struct Fields {
  pub schema: Schema,
  pub id: Field,
  pub pubkey: Field,
  pub kind: Field,
  pub created_at: Field,
  pub seq: Field,
  pub origin_seq: Field,
  pub text_std: Field,
  pub text_ja: Field,
  pub text_cjk: Field,
  pub tag: Field,
  pub reply_to: Field,
  pub root: Field,
  pub mention: Field,
  pub has: Field,
  pub site: Field,
  pub addr: Field,
  pub expiration: Field,
  pub vec_model: Field,
  pub raw: Field,
  pub source: Field,
  pub judge: Field,
  pub judge_version: Field,
  pub schema_version: Field,
}

impl Default for Fields {
  fn default() -> Self {
    let mut schema = Schema::builder();
    let id = schema.add_bytes_field("id", INDEXED | FAST);
    let pubkey = schema.add_bytes_field("pubkey", INDEXED | FAST);
    let kind = schema.add_u64_field("kind", INDEXED | FAST);
    let created_at = schema.add_u64_field("created_at", INDEXED | FAST);
    let seq = schema.add_u64_field("seq", INDEXED | FAST);
    let origin_seq = schema.add_u64_field("origin_seq", INDEXED | FAST);
    let text_std = schema.add_text_field("text_std", positional(STANDARD));
    let text_ja = schema.add_text_field("text_ja", positional(JAPANESE));
    let text_cjk = schema.add_text_field("text_cjk", positional(CJK));
    let tag = schema.add_text_field("tag", STRING);
    let reply_to = schema.add_text_field("reply_to", STRING);
    let root = schema.add_text_field("root", STRING);
    let mention = schema.add_text_field("mention", STRING);
    let has = schema.add_text_field("has", STRING);
    let site = schema.add_text_field("site", STRING);
    let addr = schema.add_text_field("addr", STRING);
    let expiration = schema.add_u64_field("expiration", FAST);
    let vec_model = schema.add_text_field("vec_model", STRING | FAST | STORED);
    let raw = schema.add_bytes_field("raw", STORED);
    let source = schema.add_text_field("source", STRING | FAST);
    let judge = schema.add_json_field(
      "judge",
      JsonObjectOptions::from(STRING).set_fast("raw").set_stored(),
    );
    let judge_version = schema.add_u64_field("judge_version", INDEXED | FAST | STORED);
    let schema_version = schema.add_u64_field("schema_version", INDEXED | FAST);
    Self {
      schema: schema.build(),
      id,
      pubkey,
      kind,
      created_at,
      seq,
      origin_seq,
      text_std,
      text_ja,
      text_cjk,
      tag,
      reply_to,
      root,
      mention,
      has,
      site,
      addr,
      expiration,
      vec_model,
      raw,
      source,
      judge,
      judge_version,
      schema_version,
    }
  }
}

fn positional(tokenizer: &str) -> TextOptions {
  TextOptions::default().set_indexing_options(
    TextFieldIndexing::default()
      .set_tokenizer(tokenizer)
      .set_index_option(IndexRecordOption::WithFreqsAndPositions),
  )
}

impl Fields {
  /// The candidate term for a raw NIP-01 tag. Verify candidates against the
  /// stored event with `matches_stored_filter` before returning them.
  pub fn tag_term(&self, name: char, value: &str) -> Option<Term> {
    tag_key(name, value).map(|key| Term::from_field_text(self.tag, &key))
  }

  pub fn stored_event(&self, searcher: &Searcher, doc: DocAddress) -> tantivy::Result<Event> {
    Ok(self.stored_event_with_size(searcher, doc)?.0)
  }

  pub fn stored_event_with_size(
    &self,
    searcher: &Searcher,
    doc: DocAddress,
  ) -> tantivy::Result<(Event, usize)> {
    let document = searcher.doc::<IndexDocument>(doc)?;
    self.event_from_document(&document)
  }

  fn event_from_document(&self, document: &IndexDocument) -> tantivy::Result<(Event, usize)> {
    let data = document
      .0
      .get_first(self.raw)
      .and_then(|value| value.as_bytes())
      .ok_or_else(|| TantivyError::SchemaError("stored event JSON is missing".into()))?;
    Event::from_json(data, data.len())
      .map(|event| (event, data.len()))
      .map_err(|_| TantivyError::SchemaError("stored event JSON is invalid".into()))
  }

  pub fn stored_indexed_event(
    &self,
    searcher: &Searcher,
    doc: DocAddress,
  ) -> tantivy::Result<IndexedEvent> {
    Ok(self.stored_indexed_event_with_size(searcher, doc)?.0)
  }

  pub fn stored_indexed_event_with_size(
    &self,
    searcher: &Searcher,
    doc: DocAddress,
  ) -> tantivy::Result<(IndexedEvent, usize)> {
    let segment = searcher.segment_reader(doc.segment_ord);
    let sources = segment
      .fast_fields()
      .str("source")?
      .ok_or_else(|| TantivyError::SchemaError("missing sources".into()))?;
    let mut names = std::collections::BTreeSet::new();
    for ord in sources.term_ords(doc.doc_id) {
      let mut name = String::new();
      if !sources.ord_to_str(ord, &mut name)? {
        return Err(TantivyError::SchemaError("invalid source ordinal".into()));
      }
      names.insert(argus_nostr::Sensitive::new(name));
    }
    let stored = searcher.doc::<IndexDocument>(doc)?;
    let judge = stored
      .0
      .get_first(self.judge)
      .ok_or_else(|| TantivyError::SchemaError("missing judge annotations".into()))?;
    let judge = serde_json::to_value(OwnedValue::from(judge.as_value()))
      .map_err(|_| TantivyError::SchemaError("invalid judge annotations".into()))?;
    let (event, size) = self.event_from_document(&stored)?;
    Ok((
      IndexedEvent {
        event,
        sources: names,
        judge_version: stored
          .0
          .get_first(self.judge_version)
          .and_then(|v| v.as_u64())
          .ok_or_else(|| TantivyError::SchemaError("missing judge version".into()))?,
        annotations: serde_json::from_value(judge)
          .map_err(|_| TantivyError::SchemaError("invalid judge annotations".into()))?,
      },
      size,
    ))
  }

  /// The summary of a document, read from its columns: the stored event is not read.
  pub fn summary(&self, searcher: &Searcher, doc: DocAddress) -> tantivy::Result<DocumentSummary> {
    let fields = searcher.segment_reader(doc.segment_ord).fast_fields();
    let missing = |what| TantivyError::SchemaError(format!("missing {what}"));
    let authors = fields.bytes("pubkey")?.ok_or_else(|| missing("authors"))?;
    let ord = authors
      .term_ords(doc.doc_id)
      .next()
      .ok_or_else(|| missing("document author"))?;
    let mut author = Vec::new();
    if !authors.ord_to_bytes(ord, &mut author)? {
      return Err(TantivyError::SchemaError("invalid author ordinal".into()));
    }
    let author = author
      .try_into()
      .map_err(|_| TantivyError::SchemaError("invalid document author".into()))?;
    let expiration = fields
      .u64("expiration")?
      .first(doc.doc_id)
      .ok_or_else(|| missing("expiration"))?;
    Ok(DocumentSummary {
      author: Pubkey::from_bytes(author),
      judge_version: fields
        .u64("judge_version")?
        .first(doc.doc_id)
        .ok_or_else(|| missing("judge version"))?,
      // `document` writes the maximum for none.
      expiration: (expiration != u64::MAX).then_some(expiration),
    })
  }

  pub fn matches_stored_filter(
    &self,
    searcher: &Searcher,
    doc: DocAddress,
    filter: &Filter,
  ) -> tantivy::Result<bool> {
    Ok(filter.matches(&self.stored_event(searcher, doc)?))
  }

  pub fn register(&self, index: &Index) -> tantivy::Result<()> {
    if index.schema() != self.schema {
      return Err(TantivyError::SchemaError(
        "unsupported Argus index schema; rebuild the index".into(),
      ));
    }
    CommitPayload::read(index)?;
    let japanese = JapaneseTokenizer::new()
      .map_err(|_| TantivyError::InvalidArgument("cannot load embedded UniDic".into()))?;
    index.tokenizers().register(STANDARD, StandardTokenizer);
    index.tokenizers().register(JAPANESE, japanese);
    index.tokenizers().register(CJK, CjkTokenizer);
    Ok(())
  }

  /// The caller must pin an immutable, complete generation while reading it.
  pub fn open_snapshot(&self, path: impl AsRef<Path>) -> tantivy::Result<Index> {
    let path = path.as_ref();
    let index = Index::open(ReadOnly::new(MmapDirectory::open(path)?))?;
    for file in required_files(&index.load_metas()?) {
      if !path.join(file).is_file() {
        return Err(TantivyError::InvalidArgument(
          "missing snapshot component".into(),
        ));
      }
    }
    self.register(&index)?;
    Ok(index)
  }

  pub fn document(
    &self,
    input: &IndexedEvent,
    seq: u64,
    origin_seq: u64,
  ) -> tantivy::Result<IndexDocument> {
    let event = &input.event;
    if !is_indexed_kind(event.kind) {
      return Err(TantivyError::InvalidArgument(
        "event kind cannot be indexed".into(),
      ));
    }
    let content = event.content.expose();
    let mut doc = TantivyDocument::default();
    doc.add_bytes(self.id, event.id.as_bytes());
    doc.add_bytes(self.pubkey, event.pubkey.as_bytes());
    doc.add_u64(self.kind, u64::from(event.kind));
    doc.add_u64(self.created_at, event.created_at);
    doc.add_u64(self.seq, seq);
    doc.add_u64(self.origin_seq, origin_seq);
    doc.add_u64(self.schema_version, SCHEMA_VERSION);
    doc.add_text(self.text_std, content);
    if contains_cjk(&normalize(content)) {
      doc.add_text(self.text_ja, content);
      doc.add_text(self.text_cjk, content);
    }
    let terms = DerivedTerms::of(event);
    for key in terms.tag {
      doc.add_text(self.tag, key);
    }
    for (field, values) in [
      (self.root, terms.root),
      (self.reply_to, terms.reply_to),
      (self.mention, terms.mention),
    ] {
      for value in values {
        doc.add_text(field, value.expose());
      }
    }
    for feature in terms.has {
      doc.add_text(self.has, feature.as_str());
    }
    for site in terms.site {
      doc.add_text(self.site, site);
    }
    if let Some(addr) = event.address() {
      doc.add_text(self.addr, addr.to_wire());
    }
    doc.add_u64(self.expiration, expiration(event).unwrap_or(u64::MAX));
    let raw = serde_json::to_vec(event)
      .map_err(|_| TantivyError::InvalidArgument("cannot encode event".into()))?;
    doc.add_bytes(self.raw, &raw);
    for source in &input.sources {
      doc.add_text(self.source, source.expose());
    }
    let annotations = input
      .annotations
      .iter()
      .map(|(name, annotation)| {
        let value = match annotation {
          Annotation::Label(label) => OwnedValue::Str(label.expose().clone()),
          Annotation::Number(n) => {
            if let Some(value) = n.as_u64() {
              OwnedValue::U64(value)
            } else if let Some(value) = n.as_i64() {
              OwnedValue::I64(value)
            } else {
              OwnedValue::F64(n.as_f64().expect("serde_json finite number"))
            }
          }
        };
        (name.clone(), value)
      })
      .collect();
    doc.add_object(self.judge, annotations);
    doc.add_u64(self.judge_version, input.judge_version);
    Ok(IndexDocument(doc))
  }
}

/// The keyword terms of an event's attribute fields, in the order `Fields::document` adds them.
/// The OpenSearch document (`argus-os`) uses the same values, so both stores agree on `t:`,
/// `#x`, `to:`, `reply:`, `has:` and `site:`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DerivedTerms {
  /// `tag_key` of every tag with a one-letter name and a value, in tag order.
  pub tag: Vec<String>,
  pub root: BTreeSet<Sensitive<String>>,
  pub reply_to: BTreeSet<Sensitive<String>>,
  pub mention: BTreeSet<Sensitive<String>>,
  pub has: BTreeSet<Media>,
  pub site: BTreeSet<String>,
}

impl DerivedTerms {
  pub fn of(event: &Event) -> Self {
    let tag = event
      .tags
      .iter()
      .filter_map(|tag| match tag.as_slice() {
        [name, value, ..] => match name.as_bytes() {
          [name] => tag_key(char::from(*name), value),
          _ => None,
        },
        _ => None,
      })
      .collect();
    let thread = thread_tags(event);
    let features = extract_features(event.content.expose(), &event.tags);
    Self {
      tag,
      root: thread.root,
      reply_to: thread.reply_to,
      mention: thread.mention,
      has: features.media,
      site: features.sites,
    }
  }
}

/// The `tag` field term of a raw NIP-01 tag: `{name}:{value}`, or `#{name}:{sha256 hex}` for a
/// value longer than [`INLINE_TAG_BYTES`]. None for a name that is not an ASCII letter.
pub fn tag_key(name: char, value: &str) -> Option<String> {
  if !name.is_ascii_alphabetic() {
    return None;
  }
  Some(if value.len() <= INLINE_TAG_BYTES {
    format!("{name}:{value}")
  } else {
    // The prefix cannot be produced by an inline tag name.
    format!("#{name}:{}", hex::encode(Sha256::digest(value.as_bytes())))
  })
}
