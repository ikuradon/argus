use std::{collections::BTreeSet, fmt, str::FromStr};

use serde::Serialize;

/// The letters of a geohash.
const ALPHABET: &[u8; 32] = b"0123456789bcdefghjkmnpqrstuvwxyz";
/// The longest geohash indexed and asked for (a cell of about 4 x 2 cm).
pub const MAX_GEOHASH: usize = 12;
/// The most cells a circle is asked for with.
pub const MAX_CELLS: usize = 64;
/// The largest radius, in metres.
pub const MAX_RADIUS: u32 = 500_000;
const EARTH_RADIUS: f64 = 6_371_000.0;

/// `value` as a geohash in lower case, cut to [`MAX_GEOHASH`] characters; None when it is empty or
/// has another character.
pub fn geohash(value: &str) -> Option<String> {
  let value = value.trim().to_ascii_lowercase();
  if value.is_empty() || !value.bytes().all(|c| ALPHABET.contains(&c)) {
    return None;
  }
  Some(value[..value.len().min(MAX_GEOHASH)].to_owned())
}

/// `geo:<geohash>` (grammar 7): the posts in the cell. `geo:<geohash>~<radius>`: the posts near
/// the middle of the cell.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Geo {
  /// 1 to [`MAX_GEOHASH`] characters.
  pub cell: String,
  /// Metres, 1 to [`MAX_RADIUS`].
  #[serde(skip_serializing_if = "Option::is_none")]
  pub radius: Option<u32>,
}

#[derive(Debug)]
pub struct GeoError;

impl FromStr for Geo {
  type Err = GeoError;

  fn from_str(value: &str) -> Result<Self, GeoError> {
    let (cell, radius) = match value.split_once('~') {
      Some((cell, radius)) => (cell, Some(metres(radius).ok_or(GeoError)?)),
      None => (value, None),
    };
    if cell.len() > MAX_GEOHASH {
      return Err(GeoError);
    }
    Ok(Self {
      cell: geohash(cell).ok_or(GeoError)?,
      radius,
    })
  }
}

impl fmt::Display for Geo {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.cell)?;
    match self.radius {
      None => Ok(()),
      Some(radius) if radius % 1_000 == 0 => write!(f, "~{}km", radius / 1_000),
      Some(radius) => write!(f, "~{radius}m"),
    }
  }
}

/// `20km`, `1.5km` (at most three decimals) or `300m`.
fn metres(value: &str) -> Option<u32> {
  let digits = |text: &str| !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit());
  let metres = if let Some(km) = value.strip_suffix("km") {
    let (whole, part) = km.split_once('.').unwrap_or((km, "0"));
    if !digits(whole) || !digits(part) || part.len() > 3 {
      return None;
    }
    whole
      .parse::<u32>()
      .ok()?
      .checked_mul(1_000)?
      .checked_add(format!("{part:0<3}").parse().ok()?)?
  } else {
    let metres = value.strip_suffix('m')?;
    digits(metres).then(|| metres.parse().ok())??
  };
  (1..=MAX_RADIUS).contains(&metres).then_some(metres)
}

/// The number of longitude and latitude cells of a geohash of `length` characters.
fn grid(length: usize) -> (i64, i64) {
  let bits = 5 * length as u32;
  (1 << bits.div_ceil(2), 1 << (bits / 2))
}

/// The longitude and latitude index of a geohash in its [`grid`].
fn index(cell: &str) -> (i64, i64) {
  let (mut lon, mut lat, mut even) = (0, 0, true);
  for c in cell.bytes() {
    let value = ALPHABET.iter().position(|&a| a == c).unwrap_or(0);
    for bit in (0..5).rev() {
      let bit = (value >> bit & 1) as i64;
      if even {
        lon = lon << 1 | bit;
      } else {
        lat = lat << 1 | bit;
      }
      even = !even;
    }
  }
  (lon, lat)
}

/// The geohash of `length` characters at an [`index`].
fn cell(length: usize, lon: i64, lat: i64) -> String {
  let bits = 5 * length;
  let (mut lon_bit, mut lat_bit) = (bits.div_ceil(2), bits / 2);
  let mut out = String::with_capacity(length);
  let mut value = 0;
  for bit in 0..bits {
    let next = if bit % 2 == 0 {
      lon_bit -= 1;
      lon >> lon_bit & 1
    } else {
      lat_bit -= 1;
      lat >> lat_bit & 1
    };
    value = value << 1 | next as usize;
    if bit % 5 == 4 {
      out.push(char::from(ALPHABET[value]));
      value = 0;
    }
  }
  out
}

/// Metres between two points in degrees.
fn distance((lon_a, lat_a): (f64, f64), (lon_b, lat_b): (f64, f64)) -> f64 {
  let (lat_a, lat_b) = (lat_a.to_radians(), lat_b.to_radians());
  let lat = ((lat_b - lat_a) / 2.0).sin();
  let lon = ((lon_b - lon_a).to_radians() / 2.0).sin();
  let h = lat * lat + lat_a.cos() * lat_b.cos() * lon * lon;
  2.0 * EARTH_RADIUS * h.min(1.0).sqrt().asin()
}

impl Geo {
  /// The cells asked for: the cell itself, or those that touch the circle, at the finest length at
  /// which they are at most [`MAX_CELLS`]. A match at the edge may lie up to a cell outside the
  /// circle, and a post whose place is coarser than these cells is not found.
  pub fn cells(&self) -> BTreeSet<String> {
    let Some(radius) = self.radius else {
      return [self.cell.clone()].into();
    };
    let (columns, rows) = grid(self.cell.len());
    let (lon, lat) = index(&self.cell);
    let centre = (
      (lon as f64 + 0.5) / columns as f64 * 360.0 - 180.0,
      (lat as f64 + 0.5) / rows as f64 * 180.0 - 90.0,
    );
    (1..=MAX_GEOHASH)
      .rev()
      .find_map(|length| circle(centre, radius.into(), length))
      .unwrap_or_default()
  }
}

/// The cells of `length` characters that touch the circle, None when there are more than
/// [`MAX_CELLS`].
fn circle(centre: (f64, f64), radius: f64, length: usize) -> Option<BTreeSet<String>> {
  let (columns, rows) = grid(length);
  let (width, height) = (360.0 / columns as f64, 180.0 / rows as f64);
  let reach = radius / EARTH_RADIUS;
  let half_lat = reach.to_degrees();
  // at a pole every longitude is near
  let ratio = reach.sin() / centre.1.to_radians().cos();
  let half_lon = if ratio < 1.0 {
    ratio.asin().to_degrees()
  } else {
    180.0
  };
  let row = |lat: f64| (((lat + 90.0) / height).floor() as i64).clamp(0, rows - 1);
  let column = |lon: f64| ((lon + 180.0) / width).floor() as i64;
  let (south, north) = (row(centre.1 - half_lat), row(centre.1 + half_lat));
  let (west, east) = if half_lon >= 180.0 {
    (0, columns - 1)
  } else {
    (column(centre.0 - half_lon), column(centre.0 + half_lon))
  };
  // the corners of the box are cut below: a circle is about 0.79 of its box
  if (north - south + 1).saturating_mul(east - west + 1) > 4 * MAX_CELLS as i64 {
    return None;
  }
  let mut cells = BTreeSet::new();
  for lat in south..=north {
    for lon in west..=east {
      let left = lon as f64 * width - 180.0;
      let bottom = lat as f64 * height - 90.0;
      let nearest = (
        centre.0.clamp(left, left + width),
        centre.1.clamp(bottom, bottom + height),
      );
      // the nearest point of a cell on another meridian is a little nearer the pole than this one
      if centre.1.abs() < 80.0 && half_lon < 90.0 && distance(centre, nearest) > radius * 1.01 {
        continue;
      }
      cells.insert(cell(length, lon.rem_euclid(columns), lat));
      if cells.len() > MAX_CELLS {
        return None;
      }
    }
  }
  Some(cells)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn at(length: usize, (lon, lat): (f64, f64)) -> String {
    let (columns, rows) = grid(length);
    cell(
      length,
      ((lon + 180.0) / 360.0 * columns as f64) as i64,
      ((lat + 90.0) / 180.0 * rows as f64) as i64,
    )
  }

  #[test]
  fn cells_are_the_standard_geohash() {
    // the example of the geohash article: 57.64911, 10.40744
    assert_eq!(at(11, (10.40744, 57.64911)), "u4pruydqqvj");
    for cell_name in ["u4pruydqqvj", "xn76urx4dzxy", "s", "00", "zz"] {
      let (lon, lat) = index(cell_name);
      assert_eq!(cell(cell_name.len(), lon, lat), cell_name);
    }
  }

  #[test]
  fn values() {
    for (text, canonical) in [
      ("XN76u", "xn76u"),
      ("xn76u~20km", "xn76u~20km"),
      ("xn76u~1.5km", "xn76u~1500m"),
      ("xn76urx4dzxy~50m", "xn76urx4dzxy~50m"),
      ("xn~2000m", "xn~2km"),
    ] {
      assert_eq!(text.parse::<Geo>().unwrap().to_string(), canonical);
    }
    for bad in [
      "",
      "a",
      "xn76u~",
      "xn76u~0m",
      "xn76u~501km",
      "xn76u~5",
      "xn76u~1.2345km",
      "xn76u~-5km",
      "35.6,139.7",
      "xn76urx4dzxyb",
      "xn76u~99999999999km",
    ] {
      assert!(bad.parse::<Geo>().is_err(), "{bad}");
    }
    assert_eq!(geohash("XN76URX4DZXYBCD").as_deref(), Some("xn76urx4dzxy"));
    assert_eq!(geohash("tokyo"), None);
  }

  /// Every point of the circle is in a cell, for places at the equator, in the north, near a pole
  /// and across the date line; and the cells stay within a cell of it.
  #[test]
  fn a_circle_is_covered_by_few_cells() {
    for place in [
      "xn76urx4dzxy",
      "s00000000000",
      "u4pruydqqvj",
      "zzzz",
      "xbpbpbpb",
      "2",
      "bpbp",
    ] {
      for radius in [1, 50, 999, 20_000, 500_000] {
        let geo = Geo {
          cell: place.into(),
          radius: Some(radius),
        };
        let cells = geo.cells();
        assert!((1..=MAX_CELLS).contains(&cells.len()), "{geo}");
        let length = cells.first().unwrap().len();
        assert!(cells.iter().all(|cell| cell.len() == length));
        let (columns, rows) = grid(place.len());
        let (lon, lat) = index(place);
        let centre = (
          (lon as f64 + 0.5) / columns as f64 * 360.0 - 180.0,
          (lat as f64 + 0.5) / rows as f64 * 180.0 - 90.0,
        );
        let reach = f64::from(radius) / EARTH_RADIUS;
        for step in 0..72 {
          let bearing = f64::from(step * 5).to_radians();
          let from = centre.1.to_radians();
          let to = (from.sin() * reach.cos() + from.cos() * reach.sin() * bearing.cos()).asin();
          let turn = (bearing.sin() * reach.sin() * from.cos())
            .atan2(reach.cos() - from.sin() * to.sin())
            .to_degrees();
          let lon = (centre.0 + turn + 180.0).rem_euclid(360.0) - 180.0;
          let point = at(length, (lon, to.to_degrees().clamp(-90.0, 89.999_999)));
          assert!(cells.contains(&point), "{geo} misses {point} at {step}");
        }
      }
    }
  }
}
