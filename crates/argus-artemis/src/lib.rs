pub mod relay;
pub mod spool;

use std::error::Error;

use argus_proto::{
  ReconcileRequest, ReconcileSnapshot, Resolution, SnapshotError, SourceControl, SourceId,
  SourcePosition, SourcedEvent, SpoolPosition, Window,
};
use tokio::sync::{mpsc, oneshot};

pub enum SourceMessage {
  // Respond only after all preceding inputs have been committed and published.
  Flush(oneshot::Sender<u64>),
  Bootstrap {
    source: SourceId,
    mark: bool,
    reply: oneshot::Sender<bool>,
  },
  Resolve {
    source: SourceId,
    ids: Vec<argus_nostr::EventId>,
    load_originals: bool,
    reply: oneshot::Sender<Resolution>,
  },
  Event(SourcedEvent),
  Live(SourcedEvent),
  StagedLive {
    events: Vec<SourcedEvent>,
    key: SourceId,
    position: SpoolPosition,
    reply: oneshot::Sender<u64>,
  },
  Control(SourceControl),
  /// Every request to vanish (kind 62) `source` holds has been sent before this message.
  VanishRead {
    source: SourceId,
  },
  /// Reactions `source` holds, for counting only, and how far they are read with these.
  Reactions {
    source: SourceId,
    reactions: Vec<argus_proto::Reaction>,
    progress: Option<argus_proto::ReactionProgress>,
  },
  /// Asks how far the reactions of `source` are counted; none before the first.
  ReactionCursor {
    source: SourceId,
    reply: oneshot::Sender<Option<argus_proto::ReactionProgress>>,
  },
  /// The cursor of the kind 5 history walk of `source`: every kind 5 event the relay held newer
  /// than `low` has been sent before this message. The writer commits it in the batch of the
  /// events it follows or a later one, never before them.
  History {
    source: SourceId,
    low: u64,
  },
  /// The committed cursor of the kind 5 history walk of `source` (`None`: not started).
  HistoryCursor {
    source: SourceId,
    reply: oneshot::Sender<Option<u64>>,
  },
  /// `since..=until` cut into windows of about `rows` of the kind 5 events `source` holds, for
  /// the re-check of a walked range. Contiguous and ascending. No reply after a stop request.
  Kind5Windows {
    source: SourceId,
    since: u64,
    until: u64,
    rows: usize,
    reply: oneshot::Sender<Vec<Window>>,
  },
  Snapshot {
    request: ReconcileRequest,
    reply: oneshot::Sender<Result<ReconcileSnapshot, SnapshotError>>,
  },
}

pub type SourceSender = mpsc::Sender<SourceMessage>;
pub type SourceReceiver = mpsc::Receiver<SourceMessage>;

pub fn channel(capacity: std::num::NonZeroUsize) -> (SourceSender, SourceReceiver) {
  mpsc::channel(capacity.get())
}

#[async_trait::async_trait]
pub trait Source: Send {
  fn id(&self) -> &SourceId;

  /// Resume from the last committed position. Sending must await capacity.
  async fn run(
    &mut self,
    position: SourcePosition,
    output: SourceSender,
  ) -> Result<(), Box<dyn Error + Send + Sync>>;
}
