use super::*;
use crate::relay::endpoint::{Address, Binding, Status};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) fn migrate(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    if tx.pragma_query_value(None, "user_version", |r| r.get::<_, u8>(0))? == 2 {
        tx.execute_batch("CREATE TABLE endpoint_generation (
              owner TEXT NOT NULL, id TEXT NOT NULL, config BLOB NOT NULL, generation TEXT NOT NULL,
              PRIMARY KEY(owner,id));
            CREATE TABLE endpoint_post (
              root TEXT NOT NULL, owner TEXT NOT NULL, origin TEXT NOT NULL, id TEXT NOT NULL,
              commitment BLOB NOT NULL, expiry INTEGER NOT NULL, outcome TEXT,
              PRIMARY KEY(root,owner,origin,id));
            CREATE INDEX endpoint_post_expiry ON endpoint_post(expiry);
            CREATE TABLE endpoint_submission (
              scope TEXT NOT NULL, id TEXT NOT NULL, origin_session TEXT NOT NULL, binding TEXT NOT NULL,
              expiry INTEGER NOT NULL, status TEXT NOT NULL, updated INTEGER NOT NULL,
              PRIMARY KEY(scope,id));
            CREATE INDEX endpoint_submission_id ON endpoint_submission(id);
            CREATE INDEX endpoint_submission_expiry ON endpoint_submission(expiry);
            CREATE INDEX endpoint_submission_poll ON endpoint_submission(scope,updated)
              WHERE status IN ('queued','unknown');
            CREATE TABLE endpoint_ingress (
              id TEXT PRIMARY KEY, source TEXT NOT NULL, expiry INTEGER NOT NULL,
              status TEXT NOT NULL, updated INTEGER NOT NULL);
            CREATE INDEX endpoint_ingress_expiry ON endpoint_ingress(expiry);
            CREATE INDEX endpoint_ingress_source ON endpoint_ingress(source,expiry);
            PRAGMA user_version=3;")?;
        // A running or crashed POST has an unknown external side effect. Do
        // not re-POST it. No delivered result is manufactured on recovery.
    }
    if tx.pragma_query_value(None, "user_version", |r| r.get::<_, u8>(0))? == 5 {
        // Old rows have no authenticated recipient binding, so leave their
        // target empty: a late read must fail closed rather than guess.
        tx.execute_batch(
            "ALTER TABLE endpoint_ingress
              ADD COLUMN target TEXT NOT NULL DEFAULT '';
            PRAGMA user_version=6;",
        )?;
    }
    Ok(())
}

// A row has outlived its retention once its expiry compares so to the horizon.
fn retention(now: u64) -> [(&'static str, u64, &'static str); 3] {
    [
        ("endpoint_post", now.saturating_sub(CLOCK_SKEW_MS), "<"),
        (
            "endpoint_submission",
            now.saturating_sub(QUEUE_TTL_MS),
            "<=",
        ),
        ("endpoint_ingress", now.saturating_sub(QUEUE_TTL_MS), "<="),
    ]
}

// Whether `collect` has a row to remove: one probe of each expiry index,
// and no write.
pub(super) fn due(db: &Connection, now: u64) -> Result<bool, Unavailable> {
    for (table, horizon, comparison) in retention(now) {
        let due: bool = db
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE expiry{comparison}?1)"),
                [horizon as i64],
                |row| row.get(0),
            )
            .map_err(|_| Unavailable)?;
        if due {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn collect(tx: &Transaction<'_>, now: u64) -> Result<(), Unavailable> {
    for (table, horizon, comparison) in retention(now) {
        tx.execute(
            &format!(
                "DELETE FROM {table} WHERE rowid IN
            (SELECT rowid FROM {table} WHERE expiry{comparison}?1 ORDER BY expiry LIMIT ?2)"
            ),
            params![horizon as i64, GC_BATCH],
        )
        .map_err(|_| Unavailable)?;
    }
    Ok(())
}

pub(in crate::intercom) enum Post {
    New,
    Recorded(Status),
    Uncertain,
    Conflict,
    Capacity,
}

fn classify_endpoint_post(
    prior: Option<(Vec<u8>, i64, Option<String>)>,
    b: &Binding,
    expiry_horizon: i64,
) -> Result<Option<Post>, Unavailable> {
    Ok(match prior {
        Some((_, expiry, _)) if expiry < expiry_horizon => None,
        Some((commitment, _, _)) if commitment != b.commitment => Some(Post::Conflict),
        Some((_, _, None)) => Some(Post::Uncertain),
        Some((_, _, Some(status))) if status == "delivered" => {
            Some(Post::Recorded(Status::Delivered))
        }
        Some((_, _, Some(status))) if status == "dropped" => Some(Post::Recorded(Status::Dropped)),
        Some(_) => return Err(Unavailable),
        None => None,
    })
}

fn endpoint_post_expiry_horizon(now: u64) -> i64 {
    i64::try_from(now.saturating_sub(CLOCK_SKEW_MS)).unwrap_or(i64::MAX)
}

pub(in crate::intercom) struct Pending {
    pub binding: Binding,
    pub origin: String,
    pub expiry: u64,
}

impl Ledger {
    // Random opaque generations are independent of URL/secret. Store only
    // a keyed local configuration comparison and retire removed identities.
    pub(in crate::intercom) fn endpoint_generations(
        &mut self,
        owner: &str,
        configs: BTreeMap<String, Vec<u8>>,
    ) -> Result<Vec<Address>, Unavailable> {
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let prior = {
            let mut stmt = tx
                .prepare("SELECT id FROM endpoint_generation WHERE owner=?1")
                .map_err(|_| Unavailable)?;
            let rows = stmt
                .query_map([owner], |row| row.get::<_, String>(0))
                .map_err(|_| Unavailable)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| Unavailable)?
        };
        for id in prior.into_iter().filter(|id| !configs.contains_key(id)) {
            tx.execute(
                "DELETE FROM endpoint_generation WHERE owner=?1 AND id=?2",
                params![owner, id],
            )
            .map_err(|_| Unavailable)?;
        }
        let mut out = Vec::new();
        for (id, bytes) in configs {
            let tag = hmac::sign(&self.digest_key, &bytes);
            let existing = tx
                .query_row(
                    "SELECT generation FROM endpoint_generation
                WHERE owner=?1 AND id=?2 AND config=?3",
                    params![owner, id, tag.as_ref()],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|_| Unavailable)?;
            let generation = match existing {
                Some(g) => g.parse().map_err(|_| Unavailable)?,
                None => {
                    let g = Uuid::new_v4();
                    tx.execute("INSERT INTO endpoint_generation VALUES (?1,?2,?3,?4)
                       ON CONFLICT(owner,id) DO UPDATE SET config=excluded.config,generation=excluded.generation",
                       params![owner, id, tag.as_ref(), g.to_string()]).map_err(|_| Unavailable)?;
                    g
                }
            };
            out.push(Address {
                id,
                owner: owner.into(),
                generation,
            });
        }
        tx.commit().map_err(|_| Unavailable)?;
        Ok(out)
    }

    pub(in crate::intercom) fn endpoint_post(
        &self,
        b: &Binding,
        now: u64,
    ) -> Result<Option<Post>, Unavailable> {
        let now = self.observed_now(now)?;
        let prior = self.db.query_row(
            "SELECT commitment,expiry,outcome FROM endpoint_post WHERE root=?1 AND owner=?2 AND origin=?3 AND id=?4",
            params![b.root, b.endpoint.owner, b.origin, b.message_id],
            |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?, row.get::<_, Option<String>>(2)?)),
        ).optional().map_err(|_| Unavailable)?;
        classify_endpoint_post(prior, b, endpoint_post_expiry_horizon(now))
    }

    pub(in crate::intercom) fn reserve_endpoint_post(
        &mut self,
        b: &Binding,
        expiry: u64,
        now: u64,
    ) -> Result<Post, Unavailable> {
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let now = advance(&tx, now)?;
        let expiry_horizon = endpoint_post_expiry_horizon(now);
        let mut prior = tx.query_row(
            "SELECT commitment,expiry,outcome FROM endpoint_post WHERE root=?1 AND owner=?2 AND origin=?3 AND id=?4",
            params![b.root, b.endpoint.owner, b.origin, b.message_id],
            |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?, row.get::<_, Option<String>>(2)?)),
        ).optional().map_err(|_| Unavailable)?;
        if matches!(prior, Some((_, expiry, _)) if expiry < expiry_horizon) {
            tx.execute(
                "DELETE FROM endpoint_post WHERE root=?1 AND owner=?2 AND origin=?3 AND id=?4 AND expiry<?5",
                params![b.root, b.endpoint.owner, b.origin, b.message_id, expiry_horizon],
            )
            .map_err(|_| Unavailable)?;
            prior = None;
        }
        let result = if let Some(prior) = classify_endpoint_post(prior, b, expiry_horizon)? {
            prior
        } else if now >= expiry {
            Post::Conflict
        } else {
            let count: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM (SELECT 1 FROM endpoint_post
                    WHERE root=?1 AND owner=?2 AND origin=?3 AND expiry>?4 LIMIT ?5)",
                    params![b.root, b.endpoint.owner, b.origin, now as i64, PER_ORIGIN],
                    |r| r.get(0),
                )
                .map_err(|_| Unavailable)?;
            if count >= PER_ORIGIN {
                Post::Capacity
            } else {
                tx.execute(
                    "INSERT INTO endpoint_post VALUES (?1,?2,?3,?4,?5,?6,NULL)",
                    params![
                        b.root,
                        b.endpoint.owner,
                        b.origin,
                        b.message_id,
                        &b.commitment[..],
                        expiry as i64
                    ],
                )
                .map_err(|_| Unavailable)?;
                Post::New
            }
        };
        tx.commit().map_err(|_| Unavailable)?;
        Ok(result)
    }

    pub(in crate::intercom) fn complete_endpoint_post(
        &mut self,
        b: &Binding,
        s: Status,
    ) -> Result<(), Unavailable> {
        let changed = self
            .db
            .execute(
                "UPDATE endpoint_post SET outcome=?6 WHERE root=?1 AND owner=?2
            AND origin=?3 AND id=?4 AND commitment=?5 AND outcome IS NULL",
                params![
                    b.root,
                    b.endpoint.owner,
                    b.origin,
                    b.message_id,
                    &b.commitment[..],
                    s.as_str()
                ],
            )
            .map_err(|_| Unavailable)?;
        if changed != 1 {
            return Err(Unavailable);
        }
        Ok(())
    }

    pub(in crate::intercom) fn track_endpoint(
        &mut self,
        scope: &str,
        b: &Binding,
        origin: &str,
        expiry: u64,
        now: u64,
    ) -> Result<(), Unavailable> {
        let binding = serde_json::to_string(b).map_err(|_| Unavailable)?;
        self.db
            .execute(
                "INSERT INTO endpoint_submission VALUES (?1,?2,?3,?4,?5,'unknown',?6)",
                params![
                    scope,
                    b.message_id,
                    origin,
                    binding,
                    expiry as i64,
                    now as i64
                ],
            )
            .map_err(|_| Unavailable)?;
        Ok(())
    }

    pub(in crate::intercom) fn pending_endpoint(
        &mut self,
        scope: &str,
    ) -> Result<Option<Pending>, Unavailable> {
        let pending: Option<(String, String, i64)> = self
            .db
            .query_row(
                "SELECT binding,origin_session,expiry FROM endpoint_submission WHERE scope=?1
               AND status IN ('queued','unknown') ORDER BY updated,rowid LIMIT 1",
                [scope],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| Unavailable)?;
        pending
            .map(|(b, origin, expiry)| {
                Ok(Pending {
                    binding: serde_json::from_str(&b).map_err(|_| Unavailable)?,
                    origin,
                    expiry: expiry.try_into().map_err(|_| Unavailable)?,
                })
            })
            .transpose()
    }

    pub(in crate::intercom) fn update_endpoint(
        &mut self,
        scope: &str,
        id: &str,
        status: Option<&str>,
        now: u64,
    ) -> Result<(), Unavailable> {
        self.db
            .execute(
                "UPDATE endpoint_submission SET status=COALESCE(?3,status),updated=?4
            WHERE scope=?1 AND id=?2 AND status IN ('queued','unknown')",
                params![scope, id, status, now as i64],
            )
            .map_err(|_| Unavailable)?;
        Ok(())
    }

    pub(in crate::intercom) fn reserve_endpoint_ingress(
        &mut self,
        id: &str,
        source: &str,
        target: &str,
        expiry: u64,
        now: u64,
    ) -> Result<bool, Unavailable> {
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let now = advance(&tx, now)?;
        if now >= expiry {
            return Ok(false);
        }
        let count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM (SELECT 1 FROM endpoint_ingress
             WHERE source=?1 AND expiry>?2 LIMIT ?3)",
                params![source, now as i64, PER_ORIGIN],
                |r| r.get(0),
            )
            .map_err(|_| Unavailable)?;
        if count >= PER_ORIGIN {
            return Ok(false);
        }
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO endpoint_ingress
                 (id,source,expiry,status,updated,target)
                 VALUES (?1,?2,?4,'unknown',?5,?3)",
                params![id, source, target, expiry as i64, now as i64],
            )
            .map_err(|_| Unavailable)?;
        tx.commit().map_err(|_| Unavailable)?;
        Ok(inserted == 1)
    }

    pub(in crate::intercom) fn settle_endpoint_ingress(
        &mut self,
        id: &str,
        status: &str,
        now: u64,
    ) -> Result<(), Unavailable> {
        self.db
            .execute(
                "UPDATE endpoint_ingress SET status=?2,updated=?3
                 WHERE id=?1 AND status<>'read'",
                params![id, status, now as i64],
            )
            .map_err(|_| Unavailable)?;
        Ok(())
    }

    pub(in crate::intercom) fn read_endpoint_ingress(
        &mut self,
        id: &str,
        target: &str,
        now: u64,
    ) -> Result<bool, Unavailable> {
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let now = advance(&tx, now)?;
        let changed = tx
            .execute(
                "UPDATE endpoint_ingress SET status='read',updated=?3
             WHERE id=?1 AND target=?2 AND expiry>=?3
               AND status IN ('unknown','delivered')",
                params![id, target, now as i64],
            )
            .map_err(|_| Unavailable)?
            == 1;
        tx.commit().map_err(|_| Unavailable)?;
        Ok(changed)
    }

    pub(in crate::intercom) fn endpoint_projection(
        &mut self,
        id: &str,
    ) -> Result<Option<(String, u64, bool)>, Unavailable> {
        let row: Option<(String, i64, bool)> = self
            .db
            .query_row(
                "SELECT status,updated,0 FROM endpoint_submission WHERE id=?1
             UNION ALL SELECT status,updated,1 FROM endpoint_ingress WHERE id=?1 LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| Unavailable)?;
        row.map(|(status, updated, ingress)| {
            Ok((
                if status == "settled_unknown" {
                    "unknown".into()
                } else {
                    status
                },
                updated.try_into().map_err(|_| Unavailable)?,
                ingress,
            ))
        })
        .transpose()
    }
}
