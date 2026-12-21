//! Time-partitioned tables on PostgreSQL, for append-mostly data that
//! grows fast (audit events, LLM call logs): each day or month is its own
//! partition, so queries on recent data touch only recent partitions and
//! retention drops whole partitions instead of deleting rows.
//!
//! ```no_run
//! use axeon_orm::partition::Partitioning;
//! use axeon_orm::Model;
//! use time::{Duration, OffsetDateTime};
//!
//! #[derive(Model)]
//! struct AuditEvent {
//!     id: i64,
//!     #[model(index)]
//!     subject: String,
//!     action: String,
//!     #[model(created_at)]
//!     created_at: OffsetDateTime,
//! }
//!
//! # async fn run(db: axeon_orm::Db) -> axeon_orm::Result<()> {
//! let audit = Partitioning::monthly(AuditEvent::CREATED_AT);
//! audit.create_table::<AuditEvent>(&db).await?;   // or save create_table_sql() as a migration
//! audit.ensure(&db, 3).await?;                     // this month and the next 3
//!
//! // From a scheduled job (e.g. axeon-jobs, daily):
//! audit.ensure(&db, 3).await?;
//! audit.drop_before(&db, OffsetDateTime::now_utc() - Duration::days(400)).await?;
//! # Ok(()) }
//! ```
//!
//! Rows are read and written through the model as usual. Inserting a row
//! whose time has no partition fails, so keep partitions created ahead
//! with [`ensure`](Partitioning::ensure).
//!
//! PostgreSQL requires a partitioned table's primary key to include the
//! partition column, so the table's key is `(id, created_at)`; the id still
//! comes from a sequence and stays unique. Other unique columns aren't
//! allowed, and upserts on `id` alone don't work on these tables.

use crate::query::Column;
use crate::value::{Kind, SqlType};
use crate::{Db, Error, Model, Result};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

/// How long each partition covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Interval {
    /// One partition per UTC day: `<table>_p2026_10_22`.
    Daily,
    /// One partition per UTC month: `<table>_p2026_10`.
    Monthly,
}

/// One partition of a table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    /// The partition's table name.
    pub name: String,
    /// Its range: from (inclusive) and to (exclusive), in UTC; `None` for
    /// `MINVALUE`/`MAXVALUE` bounds or a default partition.
    pub from: Option<OffsetDateTime>,
    /// See [`from`](Partition::from).
    pub to: Option<OffsetDateTime>,
}

/// A table partitioned by time ranges of one column; see the
/// [module docs](self).
#[derive(Clone, Debug)]
pub struct Partitioning {
    table: &'static str,
    column: &'static str,
    kind: Kind,
    interval: Interval,
}

impl Partitioning {
    /// Monthly partitions on `column` (an `OffsetDateTime`,
    /// `PrimitiveDateTime` or `Date` column).
    pub fn monthly<M: Model, T: SqlType>(column: Column<M, T>) -> Self {
        Self::new(column, Interval::Monthly)
    }

    /// Daily partitions on `column`.
    pub fn daily<M: Model, T: SqlType>(column: Column<M, T>) -> Self {
        Self::new(column, Interval::Daily)
    }

    fn new<M: Model, T: SqlType>(column: Column<M, T>, interval: Interval) -> Self {
        Self { table: M::TABLE, column: column.name(), kind: T::KIND, interval }
    }

    fn check(&self) -> Result<()> {
        match self.kind {
            Kind::DateTime | Kind::NaiveDateTime | Kind::Date => Ok(()),
            _ => Err(Error::Config(format!(
                "`{}.{}` must be a date or time column to partition by",
                self.table, self.column
            ))),
        }
    }

    /// The `CREATE TABLE ... PARTITION BY RANGE` statement (with its
    /// indexes), for a migration. Partitions come from
    /// [`ensure`](Partitioning::ensure).
    pub fn create_table_sql<M: Model>(&self) -> Result<String> {
        self.check()?;
        crate::schema::create_partitioned_table::<M>(self.column)
    }

    /// Creates the partitioned table if it doesn't exist.
    pub async fn create_table<M: Model>(&self, db: &Db) -> Result<()> {
        postgres(db)?;
        db.execute(&self.create_table_sql::<M>()?).await
    }

    /// The start of the period containing `at`.
    fn period_start(&self, at: OffsetDateTime) -> Date {
        let date = at.to_offset(UtcOffset::UTC).date();
        match self.interval {
            Interval::Daily => date,
            Interval::Monthly => date.replace_day(1).expect("day 1 exists"),
        }
    }

    fn next(&self, start: Date) -> Date {
        match self.interval {
            Interval::Daily => start.next_day().expect("date in range"),
            Interval::Monthly => {
                let (year, month) = if start.month() == Month::December {
                    (start.year() + 1, Month::January)
                } else {
                    (start.year(), start.month().next())
                };
                Date::from_calendar_date(year, month, 1).expect("the first of a month exists")
            }
        }
    }

    fn name(&self, start: Date) -> String {
        match self.interval {
            Interval::Daily => format!("{}_p{:04}_{:02}_{:02}", self.table, start.year(), u8::from(start.month()), start.day()),
            Interval::Monthly => format!("{}_p{:04}_{:02}", self.table, start.year(), u8::from(start.month())),
        }
    }

    /// A bound as an SQL literal of the column's type, in UTC whatever the
    /// session's time zone.
    fn literal(&self, date: Date) -> String {
        match self.kind {
            Kind::DateTime => format!("'{} 00:00:00+00'", date),
            Kind::NaiveDateTime => format!("'{} 00:00:00'", date),
            _ => format!("'{}'", date),
        }
    }

    /// Creates the partition for the current period and the next `ahead`
    /// periods, if missing; returns the names it created. Safe to run often
    /// and from several instances.
    pub async fn ensure(&self, db: &Db, ahead: u32) -> Result<Vec<String>> {
        self.ensure_at(db, OffsetDateTime::now_utc(), ahead).await
    }

    /// [`ensure`](Partitioning::ensure) as if it were `now`, e.g. to create
    /// partitions for a backfill of older data.
    pub async fn ensure_at(&self, db: &Db, now: OffsetDateTime, ahead: u32) -> Result<Vec<String>> {
        self.check()?;
        postgres(db)?;
        let existing: Vec<String> = self.partitions(db).await?.into_iter().map(|p| p.name).collect();
        let mut created = Vec::new();
        let mut start = self.period_start(now);
        for _ in 0..=ahead {
            let end = self.next(start);
            let name = self.name(start);
            if !existing.contains(&name) {
                db.execute(&format!(
                    "CREATE TABLE IF NOT EXISTS {} PARTITION OF {} FOR VALUES FROM ({}) TO ({})",
                    crate::sql::ident(crate::Backend::Postgres, &name),
                    crate::sql::ident(crate::Backend::Postgres, self.table),
                    self.literal(start),
                    self.literal(end)
                ))
                .await?;
                created.push(name);
            }
            start = end;
        }
        Ok(created)
    }

    /// The table's partitions, oldest first.
    pub async fn partitions(&self, db: &Db) -> Result<Vec<Partition>> {
        let pool = postgres(db)?;
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT c.relname::text, pg_get_expr(c.relpartbound, c.oid) \
             FROM pg_inherits i \
             JOIN pg_class c ON c.oid = i.inhrelid \
             JOIN pg_class p ON p.oid = i.inhparent \
             JOIN pg_namespace n ON n.oid = p.relnamespace \
             WHERE p.relname = $1 AND n.nspname = current_schema()",
        )
        .bind(self.table)
        .fetch_all(pool)
        .await?;
        let mut partitions: Vec<Partition> = rows
            .into_iter()
            .map(|(name, bound)| {
                let (from, to) = parse_bound(&bound);
                Partition { name, from, to }
            })
            .collect();
        partitions.sort_by(|a, b| a.from.cmp(&b.from).then_with(|| a.name.cmp(&b.name)));
        Ok(partitions)
    }

    /// Detaches and drops every partition that ends at or before `cutoff`
    /// (so all its rows are older); returns the names dropped. Partitions
    /// that reach past the cutoff are kept whole.
    pub async fn drop_before(&self, db: &Db, cutoff: OffsetDateTime) -> Result<Vec<String>> {
        postgres(db)?;
        let mut dropped = Vec::new();
        for partition in self.partitions(db).await? {
            if partition.to.is_some_and(|to| to <= cutoff) {
                let name = crate::sql::ident(crate::Backend::Postgres, &partition.name);
                let parent = crate::sql::ident(crate::Backend::Postgres, self.table);
                db.execute(&format!("ALTER TABLE {} DETACH PARTITION {}; DROP TABLE {};", parent, name, name)).await?;
                dropped.push(partition.name);
            }
        }
        Ok(dropped)
    }
}

fn postgres(db: &Db) -> Result<&sqlx::PgPool> {
    db.postgres().ok_or_else(|| Error::Config("partitioned tables need PostgreSQL".into()))
}

/// The range of `FOR VALUES FROM ('…') TO ('…')`, as PostgreSQL prints it.
fn parse_bound(bound: &str) -> (Option<OffsetDateTime>, Option<OffsetDateTime>) {
    let value = |part: &str| -> Option<OffsetDateTime> {
        let start = part.find('\'')? + 1;
        let end = start + part[start..].find('\'')?;
        parse_time(&part[start..end])
    };
    let Some(rest) = bound.strip_prefix("FOR VALUES FROM ") else { return (None, None) };
    match rest.split_once(" TO ") {
        Some((from, to)) => (value(from), value(to)),
        None => (None, None),
    }
}

/// A bound value: `2026-10-01 00:00:00+00`, `2026-10-01 08:00:00+08`,
/// `2026-10-01 00:00:00` or `2026-10-01`.
fn parse_time(text: &str) -> Option<OffsetDateTime> {
    let (date_str, time_and_tz) = match text.split_once(' ') {
        Some((d, rest)) => (d, Some(rest)),
        None => (text, None),
    };
    let date = Date::parse(date_str, &time::format_description::well_known::Iso8601::DATE).ok()?;
    let Some(rest) = time_and_tz else {
        return Some(PrimitiveDateTime::new(date, Time::MIDNIGHT).assume_utc());
    };
    let tz_pos = rest.find(['+', '-']);
    let (time_str, tz_str) = match tz_pos {
        Some(pos) => (&rest[..pos], Some(&rest[pos..])),
        None => (rest, None),
    };
    let time = Time::parse(time_str, &time::format_description::well_known::Iso8601::TIME).ok()?;
    let dt = PrimitiveDateTime::new(date, time);
    let offset = match tz_str {
        None => UtcOffset::UTC,
        Some(tz) => parse_offset(tz)?,
    };
    Some(dt.assume_offset(offset).to_offset(UtcOffset::UTC))
}

fn parse_offset(tz: &str) -> Option<UtcOffset> {
    let sign: i8 = match tz.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits = &tz[1..];
    let (hours, minutes): (i8, i8) = if let Some((h, m)) = digits.split_once(':') {
        (h.parse().ok()?, m.parse().ok()?)
    } else if digits.len() == 2 {
        (digits.parse().ok()?, 0)
    } else if digits.len() == 4 {
        (digits[..2].parse().ok()?, digits[2..].parse().ok()?)
    } else {
        return None;
    };
    UtcOffset::from_hms(sign * hours, sign * minutes, 0).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds() {
        let at = |s: &str| Some(OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).unwrap().to_offset(UtcOffset::UTC));
        assert_eq!(
            parse_bound("FOR VALUES FROM ('2026-10-01 00:00:00+00') TO ('2026-11-01 00:00:00+00')"),
            (at("2026-10-01T00:00:00Z"), at("2026-11-01T00:00:00Z"))
        );
        assert_eq!(
            parse_bound("FOR VALUES FROM ('2026-10-01 08:00:00+08') TO ('2026-10-02 08:00:00+08')"),
            (at("2026-10-01T00:00:00Z"), at("2026-10-02T00:00:00Z"))
        );
        assert_eq!(
            parse_bound("FOR VALUES FROM ('2026-10-01 00:00:00-05:30') TO ('2026-10-01 05:30:00+00')"),
            (at("2026-10-01T05:30:00Z"), at("2026-10-01T05:30:00Z"))
        );
        assert_eq!(parse_bound("FOR VALUES FROM ('2026-10-01 00:00:00') TO ('2026-11-01 00:00:00')").0, at("2026-10-01T00:00:00Z"));
        assert_eq!(parse_bound("FOR VALUES FROM ('2026-10-01') TO ('2026-11-01')").1, at("2026-11-01T00:00:00Z"));
        assert_eq!(parse_bound("FOR VALUES FROM (MINVALUE) TO ('2026-01-01 00:00:00+00')").0, None);
        assert_eq!(parse_bound("DEFAULT"), (None, None));
    }
}
