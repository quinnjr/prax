# chrono → time migration conventions

We are replacing the `chrono` dependency with the `time` crate (0.3) across the
entire workspace. This file is the single source of truth for how every
conversion must be done so all crates stay consistent and round-trip
compatible. Temporal values round-trip between crates as **RFC3339 / ISO-8601
strings with microsecond precision**, so the string formats below MUST match
exactly.

## Type mapping

| chrono                         | time                       |
|--------------------------------|----------------------------|
| `chrono::DateTime<chrono::Utc>`| `time::OffsetDateTime`     |
| `chrono::NaiveDateTime`        | `time::PrimitiveDateTime`  |
| `chrono::NaiveDate`            | `time::Date`               |
| `chrono::NaiveTime`            | `time::Time`               |
| `chrono::Duration`             | `time::Duration`           |
| `chrono::Utc::now()`           | `time::OffsetDateTime::now_utc()` |
| `Utc::now().date_naive()`      | `OffsetDateTime::now_utc().date()` |
| `Utc::now().time()`            | `OffsetDateTime::now_utc().time()` |

`OffsetDateTime` from our code is always UTC (offset `time::UtcOffset::UTC`).

## Cargo features

Root `Cargo.toml` `[workspace.dependencies]`:

```toml
time = { version = "0.3", features = ["serde", "formatting", "parsing", "macros"] }
```

Driver feature swaps (replace the chrono feature, keep everything else):

- `tokio-postgres`: `with-chrono-0_4` → `with-time-0_3`
- `tiberius`: `chrono` → `time`
- `bson`: `chrono-0_4` → `time-0_3`
- `sqlx`: `chrono` → `time`
- `duckdb`: **remove** the `chrono` feature entirely (duckdb 1.x has no `time`
  feature; our decoders read raw `duckdb::types::Value` integers, not the
  driver's own date/time FromSql, so no driver feature is needed).

Per-crate manifests: replace `chrono = { workspace = true, features = ["serde"] }`
(and any variant) with `time = { workspace = true }`. The workspace entry
already carries `serde`.

## String formats (must match across crates)

The canonical format descriptions. Prefer the `time::macros::format_description!`
macro (compile-time checked) for the custom ones, and the well-known RFC3339 for
offset datetimes.

```rust
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
```

- `DateTime<Utc>` RFC3339, micros, `Z` suffix
  - chrono: `v.to_rfc3339_opts(SecondsFormat::Micros, true)`
  - time: `v.format(&Rfc3339)` — note: `time`'s Rfc3339 emits full available
    precision. To force exactly 6 fractional digits and `Z`, use:
    `format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z")`
    and set the value to UTC first. Use this explicit descriptor wherever the
    old code used `SecondsFormat::Micros` so output byte-matches.
- `NaiveDateTime` ISO-8601, 6 fractional digits, no zone
  - chrono: `"%Y-%m-%dT%H:%M:%S%.6f"`
  - time: `format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]")`
- `NaiveDate`
  - chrono: `"%Y-%m-%d"`
  - time: `format_description!("[year]-[month]-[day]")` (or `Date`'s ISO via its Default `Display`, which is `YYYY-MM-DD`)
- `NaiveTime` with micros
  - chrono: `"%H:%M:%S%.6f"`
  - time: `format_description!("[hour]:[minute]:[second].[subsecond digits:6]")`
- `NaiveTime` HH:MM:SS (scalar.rs DateTimeFilter's Time, where old code used `%H:%M:%S`)
  - time: `format_description!("[hour]:[minute]:[second]")`
- Migration filename timestamp `%Y%m%d%H%M%S`
  - time: `format_description!("[year][month][day][hour][minute][second]")`
- DuckDB display `%Y-%m-%d %H:%M:%S%.f` (variable fractional)
  - time's `[subsecond]` with no digit count emits the minimal needed; to match
    chrono's `%.f` (omit when zero, else up to 9 trimmed) is not exactly
    reproducible. Use `[subsecond digits:6]` for a stable 6-digit form; update
    the corresponding test expectations in the same file.

## Parsing

- `DateTime::parse_from_rfc3339(s).with_timezone(&Utc)`
  → `OffsetDateTime::parse(s, &Rfc3339)?.to_offset(UtcOffset::UTC)`
- `NaiveDateTime::parse_from_str(s, fmt)`
  → `PrimitiveDateTime::parse(s, &desc)?`
- `NaiveDate::parse_from_str(s, "%Y-%m-%d")`
  → `Date::parse(s, &desc)?`  (or `s.parse::<Date>()`? No — use explicit desc.)
- `s.parse::<chrono::NaiveDateTime>()` (FromStr)
  → parse with the ISO descriptor above.

## Construction helpers

- `NaiveDate::from_ymd_opt(y, m, d)` →
  `Date::from_calendar_date(y, time::Month::try_from(m as u8)?, d as u8).ok()`
- `NaiveTime::from_hms_opt(h, m, s)` → `Time::from_hms(h as u8, m as u8, s as u8).ok()`
- `NaiveTime::from_hms_micro_opt(h, m, s, micro)` →
  `Time::from_hms_micro(h as u8, m as u8, s as u8, micro).ok()`
- `NaiveTime::from_hms_nano_opt(...)` → `Time::from_hms_nano(...).ok()`
- `DateTime::from_timestamp(secs, nsecs)` →
  `OffsetDateTime::from_unix_timestamp(secs).ok()` then `+ Duration::nanoseconds(n)`,
  or `OffsetDateTime::from_unix_timestamp_nanos(i128)`.
- `DateTime::from_timestamp_millis(ms)` →
  `OffsetDateTime::from_unix_timestamp_nanos((ms as i128) * 1_000_000).ok()`
- `DateTime::from_timestamp_micros(us)` →
  `OffsetDateTime::from_unix_timestamp_nanos((us as i128) * 1_000).ok()`
- `DateTime::from_timestamp_nanos(ns)` →
  `OffsetDateTime::from_unix_timestamp_nanos(ns as i128).ok()`? — `_nanos` i128.
- `dt.timestamp_millis()` → `(dt.unix_timestamp_nanos() / 1_000_000) as i64`

## Day-number (proleptic Gregorian, days since 0001-01-01)

chrono's `num_days_from_ce` / `from_num_days_from_ce_opt` use day 1 = 0001-01-01.
`time::Date` has `to_julian_day()` / `Date::from_julian_day(i32)`. These use a
different epoch. Convert via the Julian day or via an explicit 1970 epoch where
the surrounding code already offsets by `719_163` (the CE day number of
1970-01-01). The simplest stable approach for DuckDB/Scylla date32 (days since
1970-01-01):

```rust
// days since 1970-01-01 → Date
time::Date::from_julian_day(2_440_588 + days)   // 2_440_588 = Julian day of 1970-01-01
```

For code that holds a `chrono`-CE day number `n`, the equivalent 1970-based is
`n - 719_163`, then use `from_julian_day(2_440_588 + (n - 719_163))`. Keep the
existing `719_163` / `1<<31` arithmetic and only swap the final constructor.

- `num_seconds_from_midnight()` → `t.hour() as u32 * 3600 + minute*60 + second`
  (time has no direct method; compute it, or use the nanos/`Time::as_hms`).
- `from_num_seconds_from_midnight_opt(secs, nanos)` →
  `Time::from_hms_nano((secs/3600) as u8, ((secs%3600)/60) as u8, (secs%60) as u8, nanos).ok()`

## serde

The workspace `time` feature includes `serde`. `OffsetDateTime` etc. serialize
to a non-string form by default; where the old code relied on chrono's
string serde (migration `EventData`, cache backends), prefer
`#[serde(with = "time::serde::rfc3339")]` on `OffsetDateTime` fields so the JSON
wire form stays an RFC3339 string. For `Date`/`Time` fields that were strings,
use an explicit module or keep them as `String` if they were already strings.

## Codegen (prax-codegen) — emits into USER code

`prax-codegen` emits `chrono::...` paths into generated user models. Switch the
emitted paths to `::time::OffsetDateTime`, `::time::Date`, `::time::Time`.
Default-value emission:
- DateTime default `chrono::Utc::now()` → `::time::OffsetDateTime::now_utc()`
- Date default `chrono::Utc::now().date_naive()` → `::time::OffsetDateTime::now_utc().date()`
- Time default `chrono::Utc::now().time()` → `::time::OffsetDateTime::now_utc().time()`

Update `filter_category_for` string matches to recognize the new last-segment
type names: `OffsetDateTime`, `Date`, `Time` (keep old `DateTime`/`NaiveDate`/
`NaiveTime` matches too for schema-DSL names which are unchanged). Update any
tests asserting `date_naive` / emitted paths accordingly.

The generated-code fixtures in `examples/src/generated/*.rs` and any CLI
template snapshots must be regenerated/updated to the new paths.
