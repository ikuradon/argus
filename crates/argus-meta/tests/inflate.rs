//! Measurement helper, not a regression test. Adds synthetic `source_receipt` rows to an existing
//! `meta.redb` so that its size (and so the time redb needs to validate and repair it) resembles a
//! production file. Rows have the same encoding as real receipts and random keys, like event IDs.
//! The header, journal and identity are untouched, so ingest still accepts the file.
//!
//!   ARGUS_INFLATE_DB=/path/meta.redb ARGUS_INFLATE_ROWS=12000000 \
//!     cargo test --release -p argus-meta --test inflate -- --ignored --nocapture

use argus_meta::Receipt;
use argus_nostr::EventId;
use argus_proto::SourceId;
use redb::{Database, TableDefinition};

const RECEIPT: TableDefinition<&[u8], &[u8]> = TableDefinition::new("source_receipt");
const CHUNK: u64 = 400_000;

#[test]
#[ignore = "measurement helper; see the module comment"]
fn inflate_receipts() {
  let path = std::env::var("ARGUS_INFLATE_DB").expect("ARGUS_INFLATE_DB");
  let rows: u64 = std::env::var("ARGUS_INFLATE_ROWS")
    .expect("ARGUS_INFLATE_ROWS")
    .parse()
    .unwrap();
  let db = Database::open(&path).unwrap();
  let source = SourceId::new("yabu-me".into());
  let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ rows;
  let mut next = move || {
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    state
  };
  let mut done = 0;
  while done < rows {
    let tx = db.begin_write().unwrap();
    {
      let mut table = tx.open_table(RECEIPT).unwrap();
      for _ in 0..CHUNK.min(rows - done) {
        let mut id = [0u8; 32];
        for part in id.chunks_mut(8) {
          part.copy_from_slice(&next().to_le_bytes());
        }
        let key = serde_json::to_vec(&(EventId::from_bytes(id), &source)).unwrap();
        let receipt = Receipt {
          kind: 1,
          created_at: 1_700_000_000 + next() % 50_000_000,
          generation: 1,
          acquisition_started_at: Some(1_790_000_000),
          relay_backfill: true,
        };
        table
          .insert(
            key.as_slice(),
            serde_json::to_vec(&receipt).unwrap().as_slice(),
          )
          .unwrap();
      }
    }
    tx.commit().unwrap();
    done += CHUNK.min(rows - done);
    println!("inflated {done}/{rows}");
  }
  db.close().unwrap();
  println!("file bytes: {}", std::fs::metadata(&path).unwrap().len());
}
