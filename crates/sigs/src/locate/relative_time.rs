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

use crate::{
   Found,
   index::{
      Index,
      Isa,
   },
   locate::stack_arity,
   one,
};

/// Seconds per unit in the second function's table: second, minute, hour,
/// day, moment's month and year.
const UNIT_SECONDS: [f64; 6] = [1.0, 60.0, 3600.0, 86400.0, 2_629_746.0, 31_556_952.0];
const DAYS_IN_400_YEARS: f64 = 146_097.0;
const UNITS: usize = 6;

/// The relative-time bucketing and the calls that round in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

/// The one function loading the unit table and the bucketing it calls.
///
/// The bucketing is its one call before the load, and `round` the callee the
/// bucketing calls once per unit, which the same function calls once after the
/// load. Every call the runtime redirects is a direct one.
pub fn relative_time(ix: &Index<'_>) -> Found<RelativeTime> {
   if !matches!(ix.isa, Isa::X86_64 { .. }) {
      return Err("relative time reads x86 copies only".to_owned());
   }
   let table = UNIT_SECONDS
      .iter()
      .flat_map(|unit| unit.to_le_bytes())
      .collect::<Vec<_>>();
   let loads = ix
      .text(&table)
      .into_iter()
      .flat_map(|table| ix.loads_of(table..table + 1))
      .map(|(site, _)| site)
      .collect::<Vec<_>>();
   let load = one("relative time unit table load", &loads)?;
   let next_change = ix
      .function(load)
      .ok_or("the unit table's loader is not a function")?;
   let calls = next_change.calls_at();
   let (before, after) = calls.split_at(calls.partition_point(|&(site, _)| site < load));
   let (next_bucket, bucket) = match before {
      &[only] => only,
      found => return Err(format!("{} calls before the unit table load", found.len())),
   };
   let bucketing = ix.func(bucket)?;
   if stack_arity(ix, &bucketing).is_some() {
      return Err("the bucketing reads stack arguments".to_owned());
   }
   let months = bucketing.loads().into_iter().any(|at| {
      ix.image
         .read(at, 8)
         .is_some_and(|bytes| bytes == DAYS_IN_400_YEARS.to_le_bytes())
   });
   if !months {
      return Err("the bucketing does not divide by 146097 days".to_owned());
   }
   let bucket_calls = bucketing.calls_at();
   let calls_to = |calls: &[(usize, usize)], target: usize| {
      calls
         .iter()
         .filter(|&&(_, callee)| callee == target)
         .map(|&(site, _)| site)
         .collect::<Vec<_>>()
   };
   let round = after
      .iter()
      .map(|&(_, target)| target)
      .find(|&target| calls_to(&bucket_calls, target).len() == UNITS)
      .ok_or("no callee of the unit table's loader rounds every unit in the bucketing")?;
   let rounds = <[usize; UNITS]>::try_from(calls_to(&bucket_calls, round))
      .map_err(|rounds| format!("the bucketing rounds {} times", rounds.len()))?;
   if stack_arity(ix, &ix.func(round)?).is_some() {
      return Err("round reads stack arguments".to_owned());
   }
   let next_round = one("round after the unit table load", &calls_to(after, round))?;
   let direct = |site: usize| {
      matches!(ix.image.read(site, 2), Some([0xE8, _] | [0xFF, 0x15]))
   };
   if let Some(&site) = rounds
      .iter()
      .chain([&next_bucket, &next_round])
      .find(|&&site| !direct(site))
   {
      return Err(format!("the call at {site:#x} is not a direct call"));
   }
   Ok(RelativeTime {
      bucket,
      round,
      rounds,
      next_change: next_change.start,
      next_bucket,
      next_round,
   })
}
