//! Regression test: models with required `time` fields must compile, and
//! their `CreateInput::default()` must give the values chrono's `Default`
//! impls gave before the move to `time`.

use prax_orm::Model;
use prax_query::filter::{Filter, FilterValue};

#[derive(Model)]
#[prax(table = "meetings")]
struct Meeting {
    #[prax(id)]
    id: i32,
    at: time::OffsetDateTime,
    on: time::Date,
    starts: time::Time,
}

#[test]
fn create_input_default_uses_epoch_values() {
    let input = meeting::MeetingCreateInput::default();
    assert_eq!(input.at, time::OffsetDateTime::UNIX_EPOCH);
    assert_eq!(input.on, time::OffsetDateTime::UNIX_EPOCH.date());
    assert_eq!(input.starts, time::Time::MIDNIGHT);
}

#[test]
fn time_fields_get_comparison_filters() {
    let on = time::macros::date!(2026 - 01 - 02);
    let filter: Filter = meeting::on::gt(on).into();
    match filter {
        Filter::Gt(col, FilterValue::String(v)) => {
            assert_eq!(col.as_ref(), "on");
            assert_eq!(v, "2026-01-02");
        }
        other => panic!("expected Gt, got {other:?}"),
    }
    let _: Filter = meeting::at::lte(time::OffsetDateTime::UNIX_EPOCH).into();
    let _: Filter = meeting::starts::lt(time::Time::MIDNIGHT).into();
}
