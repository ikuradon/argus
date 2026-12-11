use serde::Deserialize;

pub const DEFAULT_INPUT_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum JsonInputError {
  #[error("JSON input exceeds the byte limit")]
  TooLarge,
  #[error("invalid JSON input")]
  Invalid,
}

/// Decode untrusted JSON after checking its original byte length. Errors never
/// retain the serde diagnostic, which may quote user-controlled values.
pub fn decode_json<'a, T: Deserialize<'a>>(
  input: &'a [u8],
  max_bytes: usize,
) -> Result<T, JsonInputError> {
  check_size(input, max_bytes)?;
  serde_json::from_slice(input).map_err(|_| JsonInputError::Invalid)
}

pub(crate) fn check_size(input: &[u8], max_bytes: usize) -> Result<(), JsonInputError> {
  if input.len() > max_bytes {
    Err(JsonInputError::TooLarge)
  } else {
    Ok(())
  }
}

/// Read one bounded JSONL line, draining oversized lines before returning.
pub fn read_jsonl(
  reader: &mut impl std::io::BufRead,
  max_bytes: usize,
) -> std::io::Result<Option<Result<Vec<u8>, JsonInputError>>> {
  use std::io::{BufRead, Read};
  let mut line = Vec::new();
  let limit = (max_bytes as u64).saturating_add(1);
  if reader.take(limit).read_until(b'\n', &mut line)? == 0 {
    return Ok(None);
  }
  let ended = line.last() == Some(&b'\n');
  if ended {
    line.pop();
  }
  if line.len() > max_bytes {
    if !ended {
      reader.skip_until(b'\n')?;
    }
    return Ok(Some(Err(JsonInputError::TooLarge)));
  }
  Ok(Some(Ok(line)))
}
