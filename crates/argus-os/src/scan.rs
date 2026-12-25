//! The calls only the mirror makes: its id scan, the progress of a fill and the index kept after a
//! swap.
//!
//! The id scan reads the ids of an event index in index order from a point in time: sorting by
//! `id` costs more per page the larger the index is, the `_shard_doc` order does not.

use std::{collections::BTreeSet, time::Duration};

use argus_nostr::EventId;
use hyper::Method;
use serde_json::{Value, json};

use crate::{
  client::{Body, Client, Error, MirrorState, Pit, complete, hits},
  mapping::{STATE_INDEX, events_index_version},
};

/// The id of the document in [`STATE_INDEX`] that says how far a new event index is filled. It has
/// the fields of the mirror state: `max_seq` is the highest `seq` up to which every document of
/// generation `generation` is in the index `index_uuid`.
const FILL_DOC: &str = "fill";

/// The id of the document in [`STATE_INDEX`] about the index the alias left at the last swap, kept
/// to go back to. It has the fields of the mirror state: what the index `index_uuid` held then.
const PREVIOUS_DOC: &str = "previous";

/// How long the point in time outlives the last page asked for.
const KEEP_ALIVE: Duration = Duration::from_secs(600);

/// A scan in progress: the point in time and where it is. An event index has one shard, so
/// `_shard_doc` alone orders it.
#[derive(Clone, Debug)]
pub struct IdScan {
  pub pit: Pit,
  /// Only documents whose `seq` is above this, if set.
  pub above_seq: Option<u64>,
  /// The sort value of the last document read.
  pub after: Option<u64>,
}

/// One page of a scan. No ids is the end.
#[derive(Clone, Debug, Default)]
pub struct IdPage {
  pub ids: Vec<EventId>,
  /// What [`IdScan::after`] becomes to read on.
  pub last: Option<u64>,
}

impl Client {
  /// The progress of the fill under way, if one is recorded.
  pub async fn get_fill(&self) -> Result<Option<MirrorState>, Error> {
    self.get_position(FILL_DOC).await
  }

  /// Record how far a fill is. The state index must exist.
  pub async fn put_fill(&self, fill: &MirrorState) -> Result<(), Error> {
    self.put_position(FILL_DOC, fill).await
  }

  /// Forget the fill; none recorded is success.
  pub async fn delete_fill(&self) -> Result<(), Error> {
    self.delete_position(FILL_DOC).await
  }

  /// What the index kept after the last swap held, if one is recorded.
  pub async fn get_previous(&self) -> Result<Option<MirrorState>, Error> {
    self.get_position(PREVIOUS_DOC).await
  }

  /// Record the index a swap leaves. The state index must exist.
  pub async fn put_previous(&self, previous: &MirrorState) -> Result<(), Error> {
    self.put_position(PREVIOUS_DOC, previous).await
  }

  /// Forget the index kept; none recorded is success.
  pub async fn delete_previous(&self) -> Result<(), Error> {
    self.delete_position(PREVIOUS_DOC).await
  }

  async fn get_position(&self, id: &str) -> Result<Option<MirrorState>, Error> {
    let path = format!("/{STATE_INDEX}/_doc/{id}");
    let response = match self.send(Method::GET, &path, None).await {
      Err(Error::Status { status: 404, .. }) => return Ok(None),
      other => other?,
    };
    if response.get("found").and_then(Value::as_bool) != Some(true) {
      return Ok(None);
    }
    serde_json::from_value(response.get("_source").cloned().ok_or(Error::Decode)?)
      .map(Some)
      .map_err(|_| Error::Decode)
  }

  async fn put_position(&self, id: &str, position: &MirrorState) -> Result<(), Error> {
    let value = serde_json::to_value(position).map_err(|_| Error::Decode)?;
    let path = format!("/{STATE_INDEX}/_doc/{id}");
    self
      .send(Method::PUT, &path, Some(Body::Json(value)))
      .await
      .map(drop)
  }

  async fn delete_position(&self, id: &str) -> Result<(), Error> {
    let path = format!("/{STATE_INDEX}/_doc/{id}");
    match self.send(Method::DELETE, &path, None).await {
      Err(Error::Status { status: 404, .. }) => Ok(()),
      other => other.map(drop),
    }
  }

  /// The name of the event index (`argus-events-v{N}`) whose uuid is `uuid`; None if there is none.
  pub async fn events_index_of(&self, uuid: &str) -> Result<Option<String>, Error> {
    let response = self
      .send(
        Method::GET,
        &format!("/{}*/_settings/index.uuid", crate::mapping::EVENTS_PREFIX),
        None,
      )
      .await?;
    let indexes = response.as_object().ok_or(Error::Decode)?;
    Ok(
      indexes
        .iter()
        .find(|(name, settings)| {
          events_index_version(name).is_some()
            && settings
              .pointer("/settings/index/uuid")
              .and_then(Value::as_str)
              == Some(uuid)
        })
        .map(|(name, _)| name.clone()),
    )
  }

  /// The names of the top-level fields `index` maps.
  pub async fn mapped_fields(&self, index: &str) -> Result<BTreeSet<String>, Error> {
    let response = self
      .send(Method::GET, &format!("/{index}/_mapping"), None)
      .await?;
    let indexes = response.as_object().ok_or(Error::Decode)?;
    let [mapping] = indexes.values().collect::<Vec<_>>()[..] else {
      return Err(Error::Decode);
    };
    mapping
      .pointer("/mappings/properties")
      .and_then(Value::as_object)
      .map(|properties| properties.keys().cloned().collect())
      .ok_or(Error::Decode)
  }

  /// Start a scan of what `index` holds now (refresh first).
  pub async fn start_id_scan(&self, index: &str, above_seq: Option<u64>) -> Result<IdScan, Error> {
    Ok(IdScan {
      pit: self.open_pit(index, KEEP_ALIVE).await?,
      above_seq,
      after: None,
    })
  }

  /// Up to `size` ids after where `scan` is. The scan is not moved, so a failed page can be asked
  /// for again.
  pub async fn next_ids(&self, scan: &IdScan, size: usize) -> Result<IdPage, Error> {
    let query = match scan.above_seq {
      Some(seq) => json!({"range": {"seq": {"gt": seq}}}),
      None => json!({"match_all": {}}),
    };
    let mut body = json!({
      "pit": {"id": scan.pit.id, "keep_alive": format!("{}s", KEEP_ALIVE.as_secs())},
      "query": query,
      "size": size,
      "sort": [{"_shard_doc": "asc"}],
      "track_total_hits": false,
      "_source": false,
      // Loading no stored fields: the id comes from its doc values.
      "stored_fields": "_none_",
      "docvalue_fields": ["id"],
    });
    if let Some(after) = scan.after {
      body["search_after"] = json!([after]);
    }
    let response = self
      .send(
        Method::POST,
        "/_search?allow_partial_search_results=false",
        Some(Body::Json(body)),
      )
      .await?;
    complete(&response)?;
    let hits = hits(&response)?;
    let ids = hits
      .iter()
      .map(|hit| {
        hit
          .pointer("/fields/id/0")
          .and_then(Value::as_str)
          .and_then(|id| id.parse().ok())
          .ok_or(Error::Decode)
      })
      .collect::<Result<_, Error>>()?;
    let last = match hits.last() {
      Some(hit) => Some(
        hit
          .pointer("/sort/0")
          .and_then(Value::as_u64)
          .ok_or(Error::Decode)?,
      ),
      None => None,
    };
    Ok(IdPage { ids, last })
  }

  /// Release the point in time of `scan`.
  pub async fn end_id_scan(&self, scan: &IdScan) -> Result<(), Error> {
    self.close_pit(&scan.pit).await
  }
}
