//! Where `libdiscord/crates/intl` turns a duration into a relative label.
//!
//! The bucketing is moment.js's `relativeTime` in Rust:
//! `(sret, seconds: f64, precise: bool) -> &Bucket`, rounding the duration in
//! seconds, minutes, hours, days, months (`days * 4800 / 146097`) and years
//! with one call to `round` each, then picking the unit from moment's
//! thresholds. A second function asks it when a label next changes,
//! `(seconds: u64, precise: bool) -> u64`, as `(round(seconds / unit) + 0.5) *
//! unit` from its table of seconds per unit; the clocks redrawing relative
//! labels schedule from that.

use phoenix_hook::{
   image::Image,
   x86::Line,
};

use super::{
   callee,
   hookable,
   lea_refs,
};
use crate::{
   Found,
   one,
};

/// Seconds per unit in the second function's table: second, minute, hour,
/// day, moment's month and year.
const UNIT_SECONDS: [f64; 6] = [1.0, 60.0, 3600.0, 86400.0, 2_629_746.0, 31_556_952.0];
/// moment's days in 400 years, the divisor of its days to months.
const DAYS_IN_400_YEARS: f64 = 146_097.0;
/// One `round` per unit.
const UNITS: usize = 6;

/// The relative-time bucketing and the calls that round in it.
#[derive(Clone, Copy, Debug)]
pub struct RelativeTime {
   /// `(sret, seconds: f64, precise: bool) -> &Bucket`.
   pub bucket:      usize,
   /// `round(f64) -> f64`, the C library's.
   pub round:       usize,
   /// The bucketing's calls of `round`, one per unit.
   pub rounds:      [usize; UNITS],
   /// When a label next changes, `(seconds: u64, precise: bool) -> u64`.
   pub next_change: usize,
   /// Its call of the bucketing.
   pub next_bucket: usize,
   /// Its call of `round` on `seconds / unit`.
   pub next_round:  usize,
}

/// The whole of the function starting at `func`, decoded.
fn decode(image: &Image<'_>, func: usize, name: &str) -> Found<Vec<Line>> {
   let (start, end) = image
      .function_bounds(func)
      .filter(|&(start, _)| start == func)
      .ok_or_else(|| format!("{name} has no unwind entry"))?;
   let code = image
      .read(start, end - start)
      .ok_or_else(|| format!("{name} is unmapped"))?;
   Ok(phoenix_hook::x86::disasm(code, start, usize::MAX))
}

/// The one function loading the unit table, the bucketing it calls before the
/// load, and the callee the bucketing calls once per unit, which the same
/// function calls once after the load.
pub fn relative_time(image: &Image<'_>) -> Found<RelativeTime> {
   let table = UNIT_SECONDS
      .iter()
      .flat_map(|unit| unit.to_le_bytes())
      .collect::<Vec<_>>();
   let loads = image
      .find_bytes(&table)
      .into_iter()
      .flat_map(|table| lea_refs(image, table))
      .collect::<Vec<_>>();
   let load = one("relative time unit table load", &loads)?;
   let next_change = image
      .function_bounds(load)
      .ok_or("the unit table's loader has no unwind entry")?
      .0;
   let lines = decode(image, next_change, "the unit table's loader")?;
   let calls = |lines: &[Line]| {
      lines
         .iter()
         .filter_map(|line| Some((line.addr, callee(image, line)?)))
         .collect::<Vec<_>>()
   };
   let (before, after) = lines.split_at(lines.partition_point(|line| line.addr < load));
   let (next_bucket, bucket) = match calls(before).as_slice() {
      &[only] => only,
      found => return Err(format!("{} calls before the unit table load", found.len())),
   };

   let bucket_lines = decode(image, bucket, "the bucketing")?;
   let months = bucket_lines.iter().any(|line| {
      line.text.starts_with("divsd ")
         && line
            .target
            .and_then(|at| image.read(at, 8))
            .is_some_and(|bytes| bytes == DAYS_IN_400_YEARS.to_le_bytes())
   });
   if !months {
      return Err("the bucketing does not divide by 146097 days".to_owned());
   }
   let bucket_calls = calls(&bucket_lines);
   let calls_to = |calls: &[(usize, usize)], target: usize| {
      calls
         .iter()
         .filter(|&&(_, callee)| callee == target)
         .map(|&(site, _)| site)
         .collect::<Vec<_>>()
   };
   let after_calls = calls(after);
   let round = after_calls
      .iter()
      .map(|&(_, target)| target)
      .find(|&target| calls_to(&bucket_calls, target).len() == UNITS)
      .ok_or("no callee of the unit table's loader rounds every unit in the bucketing")?;
   let rounds = <[usize; UNITS]>::try_from(calls_to(&bucket_calls, round))
      .map_err(|rounds| format!("the bucketing rounds {} times", rounds.len()))?;
   let next_round = one(
      "round after the unit table load",
      &calls_to(&after_calls, round),
   )?;
   let hookable_at = |site: usize, lines: &[Line]| {
      lines
         .iter()
         .find(|line| line.addr == site)
         .is_some_and(|line| hookable(image, line))
   };
   if let Some(site) = rounds
      .iter()
      .copied()
      .find(|&site| !hookable_at(site, &bucket_lines))
      .or_else(|| {
         [next_bucket, next_round]
            .into_iter()
            .find(|&site| !hookable_at(site, &lines))
      })
   {
      return Err(format!("the call at {site:#x} cannot be hooked"));
   }
   Ok(RelativeTime {
      bucket,
      round,
      rounds,
      next_change,
      next_bucket,
      next_round,
   })
}
