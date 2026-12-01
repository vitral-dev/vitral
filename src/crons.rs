//! `cronJobs().interval(...)` / `.cron(...)`: the engine stores `crons(name, schedule, next_run)` and,
//! in a transaction with the row locked, inserts the job for the due slot with
//! `idempotency_key = cron:<name>:<slot>` (unique index). A slot runs once even with
//! several replicas or restarts; slots missed while the engine was down run only once.

use chrono::{DateTime, Datelike, Duration, TimeZone, Timelike, Utc};
use serde_json::Value;
use sqlx::PgPool;

/// Reserved idempotencyKey prefix for a cron slot.
pub const KEY_PREFIX: &str = "cron:";

#[derive(Debug, Clone, PartialEq)]
pub enum Schedule {
    /// Every `ms` milliseconds, aligned to the epoch.
    Interval(i64),
    Cron(CronExpr),
}

#[derive(Debug, Clone)]
pub struct CronDecl {
    pub name: String,
    pub schedule: Schedule,
    pub schedule_json: Value,
    pub func: String,
    pub args: Value,
}

/// `min hour day-of-month month day-of-week`, in UTC. `*`, lists, ranges and `/step`.
#[derive(Debug, Clone, PartialEq)]
pub struct CronExpr {
    minutes: Vec<bool>,
    hours: Vec<bool>,
    dom: Vec<bool>,
    months: Vec<bool>,
    dow: Vec<bool>,
    dom_any: bool,
    dow_any: bool,
}

fn field(text: &str, lo: u32, hi: u32) -> Result<(Vec<bool>, bool), String> {
    let mut set = vec![false; (hi + 1) as usize];
    // Like cronie: a field that starts with `*` (including `*/n`) counts as unrestricted for the
    // day-of-month OR day-of-week rule.
    let any = text.starts_with('*');
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, s.parse::<u32>().map_err(|_| format!("invalid step: {part}"))?),
            None => (part, 1),
        };
        if step == 0 {
            return Err(format!("step 0: {part}"));
        }
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (
                a.parse().map_err(|_| format!("invalid value: {part}"))?,
                b.parse().map_err(|_| format!("invalid value: {part}"))?,
            )
        } else {
            let v: u32 = range.parse().map_err(|_| format!("invalid value: {part}"))?;
            (v, if part.contains('/') { hi } else { v })
        };
        if a < lo || b > hi || a > b {
            return Err(format!("out of range: {part}"));
        }
        for v in (a..=b).step_by(step as usize) {
            set[v as usize] = true;
        }
    }
    Ok((set, any))
}

impl CronExpr {
    pub fn parse(text: &str) -> Result<Self, String> {
        let parts: Vec<&str> = text.split_whitespace().collect();
        if parts.len() != 5 {
            return Err("cron: expected 5 fields (min hour day month weekday)".into());
        }
        let (minutes, _) = field(parts[0], 0, 59)?;
        let (hours, _) = field(parts[1], 0, 23)?;
        let (dom, dom_any) = field(parts[2], 1, 31)?;
        let (months, _) = field(parts[3], 1, 12)?;
        let (mut dow, dow_any) = field(parts[4], 0, 7)?;
        if dow[7] {
            dow[0] = true;
        }
        Ok(Self { minutes, hours, dom, months, dow, dom_any, dow_any })
    }

    fn day_matches(&self, t: &DateTime<Utc>) -> bool {
        let dom = self.dom[t.day() as usize];
        let dow = self.dow[t.weekday().num_days_from_sunday() as usize];
        // Like cron: if both day fields are restricted, matching either one is enough.
        let day = match (self.dom_any, self.dow_any) {
            (true, true) => true,
            (true, false) => dow,
            (false, true) => dom,
            (false, false) => dom || dow,
        };
        self.months[t.month() as usize] && day
    }

    /// First minute strictly after `after`.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut t = Utc
            .with_ymd_and_hms(after.year(), after.month(), after.day(), after.hour(), after.minute(), 0)
            .single()?
            + Duration::minutes(1);
        // Skips by day and by hour. Nine years cover the longest gap between two February 29ths
        // (2096 → 2104).
        let end = t + Duration::days(9 * 366);
        while t <= end {
            if !self.day_matches(&t) {
                t = Utc.with_ymd_and_hms(t.year(), t.month(), t.day(), 0, 0, 0).single()? + Duration::days(1);
            } else if !self.hours[t.hour() as usize] {
                t = Utc.with_ymd_and_hms(t.year(), t.month(), t.day(), t.hour(), 0, 0).single()? + Duration::hours(1);
            } else if self.minutes[t.minute() as usize] {
                return Some(t);
            } else {
                t += Duration::minutes(1);
            }
        }
        None
    }
}

impl Schedule {
    pub fn parse(value: &Value) -> Result<Self, String> {
        match value.get("kind").and_then(Value::as_str) {
            Some("interval") => {
                let ms = value.get("ms").and_then(Value::as_i64).ok_or("interval without ms")?;
                if ms < 1_000 {
                    return Err("interval: at least 1 second".into());
                }
                Ok(Schedule::Interval(ms))
            }
            Some("cron") => Ok(Schedule::Cron(CronExpr::parse(
                value.get("expr").and_then(Value::as_str).ok_or("cron without expr")?,
            )?)),
            _ => Err("unknown schedule".into()),
        }
    }

    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Schedule::Interval(ms) => {
                let now = after.timestamp_millis();
                let next = (now.div_euclid(*ms) + 1) * ms;
                Utc.timestamp_millis_opt(next).single()
            }
            Schedule::Cron(expr) => expr.next_after(after),
        }
    }
}

/// Syncs the `crons` table with what the scene declares. A new or changed cron starts at
/// its next slot; one that is no longer declared is deleted.
pub async fn sync(pool: &PgPool, declared: &[CronDecl]) -> Result<(), String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    sqlx::query("SELECT pg_advisory_xact_lock(7243002)")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let now = Utc::now();
    for decl in declared {
        let next = decl
            .schedule
            .next_after(now)
            .ok_or_else(|| format!("cron {}: there is no next slot", decl.name))?;
        sqlx::query(
            "INSERT INTO crons (name, schedule, fn, args, next_run) VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (name) DO UPDATE SET fn = EXCLUDED.fn, args = EXCLUDED.args, \
               schedule = EXCLUDED.schedule, \
               next_run = CASE WHEN crons.schedule = EXCLUDED.schedule THEN crons.next_run ELSE EXCLUDED.next_run END",
        )
        .bind(&decl.name)
        .bind(sqlx::types::Json(&decl.schedule_json))
        .bind(&decl.func)
        .bind(sqlx::types::Json(&decl.args))
        .bind(next)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    let names: Vec<String> = declared.iter().map(|d| d.name.clone()).collect();
    sqlx::query("DELETE FROM crons WHERE NOT (name = ANY($1))")
        .bind(&names)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())
}

#[derive(sqlx::FromRow)]
struct Due {
    name: String,
    schedule: Value,
    func: String,
    args: Value,
    next_run: DateTime<Utc>,
}

/// Inserts the jobs for due slots. Returns how many it inserted.
pub async fn tick(pool: &PgPool) -> Result<usize, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let due: Vec<Due> = sqlx::query_as(
        "SELECT name, schedule, fn AS func, args, next_run FROM crons \
         WHERE next_run <= now() ORDER BY next_run FOR UPDATE SKIP LOCKED LIMIT 100",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut inserted = 0;
    // The database clock, the same one that picked the due rows.
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    for row in due {
        // A broken cron does not hold up the others: it is parked far in the future and the rest go on.
        let Ok(schedule) = Schedule::parse(&row.schedule) else {
            park(&mut tx, &row.name, now).await?;
            continue;
        };
        let key = format!("{KEY_PREFIX}{}:{}", row.name, row.next_run.timestamp_millis());
        let done = sqlx::query(
            "INSERT INTO jobs (id, name, args, idempotency_key, run_at, status, attempts) \
             VALUES ($1, $2, $3, $4, now(), 'pending', 0) ON CONFLICT DO NOTHING",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(&row.func)
        .bind(sqlx::types::Json(&row.args))
        .bind(&key)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected();
        inserted += done as usize;
        // Missed slots (engine down) do not pile up: the next one is the first after now.
        let Some(next) = schedule.next_after(now.max(row.next_run)) else {
            park(&mut tx, &row.name, now).await?;
            continue;
        };
        sqlx::query("UPDATE crons SET next_run = $2 WHERE name = $1")
            .bind(&row.name)
            .bind(next)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(inserted)
}

async fn park(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, name: &str, now: DateTime<Utc>) -> Result<(), String> {
    sqlx::query("UPDATE crons SET next_run = $2 WHERE name = $1")
        .bind(name)
        .bind(now + Duration::days(365 * 100))
        .execute(&mut **tx)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn cron_expressions() {
        let e = CronExpr::parse("*/15 9-17 * * 1-5").unwrap();
        assert_eq!(e.next_after(at("2026-10-14T08:59:00Z")), Some(at("2026-10-14T09:00:00Z")));
        assert_eq!(e.next_after(at("2026-10-14T09:00:00Z")), Some(at("2026-10-14T09:15:00Z")));
        // Friday 17:45 → Monday 09:00.
        assert_eq!(e.next_after(at("2026-10-16T17:45:00Z")), Some(at("2026-10-19T09:00:00Z")));
        // `*/1` in day-of-month counts as unrestricted: Mondays only (2026-10-19), not every day.
        let mondays = CronExpr::parse("0 0 */1 * 1").unwrap();
        assert_eq!(mondays.next_after(at("2026-10-14T00:00:00Z")), Some(at("2026-10-19T00:00:00Z")));
        assert!(CronExpr::parse("0/4294967295 * * * *").is_ok());
        let feb = CronExpr::parse("0 0 29 2 *").unwrap();
        assert_eq!(feb.next_after(at("2096-03-01T00:00:00Z")), Some(at("2104-02-29T00:00:00Z")));
        assert_eq!(feb.next_after(at("2026-03-01T00:00:00Z")), Some(at("2028-02-29T00:00:00Z")));
        assert!(CronExpr::parse("60 * * * *").is_err());
        assert!(CronExpr::parse("* * *").is_err());
        assert!(CronExpr::parse("*/0 * * * *").is_err());
    }

    #[test]
    fn aligned_intervals() {
        let s = Schedule::Interval(60_000);
        assert_eq!(s.next_after(at("2026-10-14T10:00:30Z")), Some(at("2026-10-14T10:01:00Z")));
        assert_eq!(s.next_after(at("2026-10-14T10:01:00Z")), Some(at("2026-10-14T10:02:00Z")));
    }
}
