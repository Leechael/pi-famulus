//! Device ingress authority, independent of delivery history and legacy dedup.
mod endpoint;
pub(super) use endpoint::Post;

use super::prekey::{CLOCK_SKEW_MS, QUEUE_TTL_MS};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

const PER_ORIGIN: i64 = 4096;
const GC_BATCH: i64 = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Lifetime {
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

impl Lifetime {
    pub(super) fn boundary(self) -> Option<u64> {
        let cap = self
            .created_at_ms
            .checked_add(QUEUE_TTL_MS)?
            .checked_add(CLOCK_SKEW_MS)?;
        let end = self.expires_at_ms.checked_add(CLOCK_SKEW_MS)?;
        (self.created_at_ms <= self.expires_at_ms
            && self.expires_at_ms <= cap
            && end <= i64::MAX as u64)
            .then_some(end)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum PathTaken {
    Direct {
        generation: u64,
        epoch: String,
    },
    Relay {
        scope: String,
        generation: u64,
        recipient: String,
        commitment: [u8; 32],
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Key {
    pub root: String,
    pub origin: String,
    pub id: String,
}

#[derive(Serialize)]
pub(super) struct Semantics<'a> {
    pub target: &'a str,
    pub from: &'a str,
    pub reply_to: &'a str,
    pub mode: &'a str,
    pub body: &'a str,
    pub lifetime: Lifetime,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Attempt {
    pub key: Key,
    pub target: String,
    pub local_id: String,
    pub path: PathTaken,
    pub boundary: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Proven {
    Delivered,
    Read,
}

impl Proven {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Read => "read",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Reservation {
    New(Box<Attempt>),
    Existing(Option<Proven>),
    InFlight,
    Conflict,
    Expired,
    Capacity,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Unavailable;

pub(super) struct Ledger {
    db: Connection,
    digest_key: hmac::Key,
    pub(super) receipt_dirty: bool,
    #[cfg(test)]
    fail_next_finish: bool,
    // One recovery writer per manager state directory, including across exec.
    _owner: OwnerLock,
}

struct OwnerLock(fs::File);

impl Drop for OwnerLock {
    fn drop(&mut self) {
        // On Unix, a concurrent fork can retain this open file description
        // until exec. Unlock explicitly so dropping the ledger releases it.
        let _ = self.0.unlock();
    }
}

impl Ledger {
    pub(super) fn open(dir: &Path) -> Result<Self, Unavailable> {
        let inner = || -> Option<Self> {
            let path = dir.join("device-ingress.sqlite3");
            let owner = private_file(&dir.join("device-ingress.lock")).ok()?;
            owner.try_lock().ok()?;
            let owner = OwnerLock(owner);
            private_file(&path).ok()?;
            let mut db = Connection::open(path).ok()?;
            db.execute_batch("PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;")
                .ok()?;
            let tx = db.transaction().ok()?;
            match tx
                .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .ok()?
            {
                0 => {
                    let mut secret = [0u8; 32];
                    SystemRandom::new().fill(&mut secret).ok()?;
                    tx.execute_batch("CREATE TABLE meta (id INTEGER PRIMARY KEY CHECK(id=1), floor INTEGER NOT NULL, secret BLOB NOT NULL);
                        CREATE TABLE ingress (
                          root TEXT NOT NULL, origin TEXT NOT NULL, id TEXT NOT NULL,
                          target TEXT NOT NULL, digest BLOB NOT NULL, created INTEGER NOT NULL, expires INTEGER NOT NULL, boundary INTEGER NOT NULL,
                          path TEXT NOT NULL, local_id TEXT NOT NULL UNIQUE,
                          state INTEGER NOT NULL CHECK(state BETWEEN 0 AND 4),
                          PRIMARY KEY(root, origin, id));
                        CREATE TABLE relay_submission (scope TEXT NOT NULL,id TEXT NOT NULL,binding BLOB NOT NULL,spki BLOB NOT NULL,boundary INTEGER NOT NULL,PRIMARY KEY(scope,id));
                        CREATE TABLE receipt_outbox (
                          seq INTEGER PRIMARY KEY, scope TEXT NOT NULL, origin TEXT NOT NULL, id TEXT NOT NULL, status TEXT NOT NULL,
                          commitment BLOB NOT NULL, route TEXT NOT NULL, boundary INTEGER NOT NULL,
                          UNIQUE(scope,origin,id,status,commitment));
                        CREATE INDEX expiration ON ingress (boundary) WHERE state <> 0;
                        PRAGMA user_version=1;").ok()?;
                    tx.execute("INSERT INTO meta VALUES (1, 0, ?1)", [secret.as_slice()])
                        .ok()?;
                }
                1..=6 => {}
                _ => return None,
            }
            if tx
                .pragma_query_value(None, "user_version", |r| r.get::<_, u8>(0))
                .ok()?
                == 1
            {
                tx.execute_batch(
                    "CREATE TABLE relay_open (
                    root TEXT NOT NULL, origin TEXT NOT NULL, id TEXT NOT NULL,
                    boundary INTEGER NOT NULL, PRIMARY KEY(root,origin,id));
                    CREATE INDEX relay_open_expiration ON relay_open(boundary);
                    ALTER TABLE relay_submission ADD COLUMN envelope BLOB;
                    ALTER TABLE relay_submission ADD COLUMN proof_state INTEGER NOT NULL DEFAULT 0;
                    PRAGMA user_version=2;",
                )
                .ok()?;
            }
            endpoint::migrate(&tx).ok()?;
            if tx
                .pragma_query_value(None, "user_version", |r| r.get::<_, u8>(0))
                .ok()?
                == 3
            {
                // Preserve the old FIFO order and make existing rows immediately due.
                tx.execute_batch("ALTER TABLE receipt_outbox RENAME TO receipt_outbox_v3;
                    CREATE TABLE receipt_outbox (
                      seq INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL,
                      origin TEXT NOT NULL, id TEXT NOT NULL, status TEXT NOT NULL,
                      commitment BLOB NOT NULL, route TEXT NOT NULL, boundary INTEGER NOT NULL,
                      attempts INTEGER NOT NULL DEFAULT 0, next_try INTEGER NOT NULL DEFAULT 0,
                      UNIQUE(scope,origin,id,status,commitment));
                    INSERT INTO receipt_outbox(seq,scope,origin,id,status,commitment,route,boundary)
                      SELECT seq,scope,origin,id,status,commitment,route,boundary FROM receipt_outbox_v3
                      ORDER BY seq DESC LIMIT 1024;
                    DROP TABLE receipt_outbox_v3;
                    CREATE INDEX receipt_due ON receipt_outbox(scope,next_try,seq);
                    PRAGMA user_version=4;").ok()?;
            }
            if tx
                .pragma_query_value(None, "user_version", |r| r.get::<_, u8>(0))
                .ok()?
                == 4
            {
                // Earlier owners recorded all POST failures as dropped. Do
                // not re-attest that unproven result after migration.
                tx.execute_batch(
                    "ALTER TABLE meta ADD COLUMN forward_jump INTEGER NOT NULL DEFAULT 0;
                    UPDATE endpoint_post SET outcome=NULL WHERE outcome='dropped';
                    PRAGMA user_version=5;",
                )
                .ok()?;
            }
            endpoint::migrate(&tx).ok()?;
            let secret: Vec<u8> = tx
                .query_row("SELECT secret FROM meta WHERE id=1", [], |r| r.get(0))
                .ok()?;
            if secret.len() != 32 {
                return None;
            }
            tx.execute("UPDATE ingress SET state=1 WHERE state=0", [])
                .ok()?;
            tx.commit().ok()?;
            Some(Self {
                db,
                receipt_dirty: false,
                #[cfg(test)]
                fail_next_finish: false,
                digest_key: hmac::Key::new(hmac::HMAC_SHA256, &secret),
                _owner: owner,
            })
        };
        inner().ok_or(Unavailable)
    }

    pub(super) fn forward_jump(&self) -> Result<u64, Unavailable> {
        self.db
            .query_row("SELECT forward_jump FROM meta WHERE id=1", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|jump| jump as u64)
            .map_err(|_| Unavailable)
    }

    pub(super) fn observed_now(&self, now: u64) -> Result<u64, Unavailable> {
        self.db
            .query_row("SELECT floor FROM meta WHERE id=1", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|floor| now.max(floor as u64))
            .map_err(|_| Unavailable)
    }

    pub(super) fn floor(&mut self, now: u64) -> Result<u64, Unavailable> {
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let floor = advance(&tx, now)?;
        endpoint::collect(&tx, floor)?;
        tx.commit().map_err(|_| Unavailable)?;
        Ok(floor)
    }

    // Removes endpoint records past their retention, as `floor` does, for a
    // caller with no other reason to write. With none past it this only
    // reads: the persisted floor moves together with a removal and not
    // otherwise, so a pass over an idle ledger leaves the file as it is.
    // True while more is past its retention than this bounded pass removed.
    pub(super) fn collect(&mut self, now: u64) -> Result<bool, Unavailable> {
        let now = self.observed_now(now)?;
        if !endpoint::due(&self.db, now)? {
            return Ok(false);
        }
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        // How far a removal moves the floor is the time since the ledger
        // was last written. That says nothing about the clock, so it is
        // not recorded as a forward jump.
        let floor = advance_floor(&tx, now, false)?;
        endpoint::collect(&tx, floor)?;
        tx.commit().map_err(|_| Unavailable)?;
        endpoint::due(&self.db, now)
    }

    // Authenticated attempts get one durable open opportunity. Even a crash
    // before HPKE completes consumes the attempt; it cannot become an oracle.
    pub(super) fn reserve_open(
        &mut self,
        key: &Key,
        lifetime: Lifetime,
        now: u64,
    ) -> Result<bool, Unavailable> {
        let Some(boundary) = lifetime.boundary() else {
            return Ok(false);
        };
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let now = advance(&tx, now)?;
        tx.execute(
            "DELETE FROM relay_open WHERE root=?1 AND origin=?2 AND id=?3 AND boundary<?4",
            params![key.root, key.origin, key.id, now as i64],
        )
        .map_err(|_| Unavailable)?;
        let permitted = now <= boundary
            && lifetime.created_at_ms <= now.saturating_add(CLOCK_SKEW_MS)
            && origin_has_room(&tx, key, now)?;
        let reserved = permitted
            && tx
                .execute(
                    "INSERT OR IGNORE INTO relay_open VALUES (?1,?2,?3,?4)",
                    params![key.root, key.origin, key.id, boundary as i64],
                )
                .map_err(|_| Unavailable)?
                == 1;
        tx.commit().map_err(|_| Unavailable)?;
        Ok(reserved)
    }

    pub(super) fn release_open(&mut self, key: &Key) -> Result<(), Unavailable> {
        self.db
            .execute(
                "DELETE FROM relay_open WHERE root=?1 AND origin=?2 AND id=?3",
                params![key.root, key.origin, key.id],
            )
            .map_err(|_| Unavailable)?;
        Ok(())
    }

    pub(super) fn reserve(
        &mut self,
        key: Key,
        semantic: &Semantics<'_>,
        path: PathTaken,
        now: u64,
    ) -> Result<Reservation, Unavailable> {
        let Some(boundary) = semantic.lifetime.boundary() else {
            return Ok(Reservation::Expired);
        };
        let bytes = zeroize::Zeroizing::new(serde_json::to_vec(semantic).map_err(|_| Unavailable)?);
        let digest = hmac::sign(&self.digest_key, &bytes);
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let now = advance(&tx, now)?;
        let args = params![key.root, key.origin, key.id];
        let mut prior: Option<(Vec<u8>, i64, i64)> = tx
            .query_row(
                "SELECT digest,state,boundary FROM ingress WHERE root=?1 AND origin=?2 AND id=?3",
                args,
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| Unavailable)?;
        if prior
            .as_ref()
            .is_some_and(|(_, _, stored_boundary)| *stored_boundary < now as i64)
        {
            tx.execute(
                "DELETE FROM ingress WHERE root=?1 AND origin=?2 AND id=?3 AND boundary<?4",
                params![key.root, key.origin, key.id, now as i64],
            )
            .map_err(|_| Unavailable)?;
            prior = None;
        }
        let result = if let Some((old, state, _)) = prior.filter(|_| now <= boundary) {
            if old == digest.as_ref() {
                if state == 0 {
                    Reservation::InFlight
                } else {
                    Reservation::Existing(match state {
                        3 => Some(Proven::Delivered),
                        4 => Some(Proven::Read),
                        _ => None,
                    })
                }
            } else {
                Reservation::Conflict
            }
        } else if now > boundary
            || semantic.lifetime.created_at_ms > now.saturating_add(CLOCK_SKEW_MS)
        {
            Reservation::Expired
        } else {
            if !origin_has_room(&tx, &key, now)? {
                Reservation::Capacity
            } else {
                let attempt = Attempt {
                    key,
                    path,
                    target: semantic.target.to_owned(),
                    local_id: format!("remote-{}", uuid::Uuid::new_v4()),
                    boundary,
                };
                let path = serde_json::to_string(&attempt.path).map_err(|_| Unavailable)?;
                tx.execute(
                    "INSERT INTO ingress VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0)",
                    params![
                        attempt.key.root,
                        attempt.key.origin,
                        attempt.key.id,
                        attempt.target,
                        digest.as_ref(),
                        semantic.lifetime.created_at_ms as i64,
                        semantic.lifetime.expires_at_ms as i64,
                        attempt.boundary as i64,
                        path,
                        attempt.local_id
                    ],
                )
                .map_err(|_| Unavailable)?;
                Reservation::New(Box::new(attempt))
            }
        };
        tx.commit().map_err(|_| Unavailable)?;
        Ok(result)
    }

    // A read racing the local write can independently prove injection. Never
    // release or downgrade that row, even if the write's waiter later fails.
    #[cfg(test)]
    pub(super) fn fail_next_finish(&mut self) {
        self.fail_next_finish = true;
    }

    pub(super) fn finish(
        &mut self,
        a: &Attempt,
        result: Result<Proven, bool>,
    ) -> Result<Option<Proven>, Unavailable> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next_finish) {
            return Err(Unavailable);
        }
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let local = [&a.local_id];
        match result {
            Err(false) => tx.execute("DELETE FROM ingress WHERE local_id=?1 AND state=0", local),
            Err(true) => tx.execute(
                "UPDATE ingress SET state=1 WHERE local_id=?1 AND state=0",
                local,
            ),
            Ok(Proven::Delivered) => tx.execute(
                "UPDATE ingress SET state=3 WHERE local_id=?1 AND state<3",
                local,
            ),
            Ok(Proven::Read) => tx.execute("UPDATE ingress SET state=4 WHERE local_id=?1", local),
        }
        .map_err(|_| Unavailable)?;
        let proved = tx
            .query_row("SELECT state FROM ingress WHERE local_id=?1", local, |r| {
                r.get::<_, i64>(0)
            })
            .optional()
            .map_err(|_| Unavailable)?;
        if result == Err(false) && proved.is_none() && matches!(a.path, PathTaken::Relay { .. }) {
            tx.execute(
                "DELETE FROM relay_open WHERE root=?1 AND origin=?2 AND id=?3",
                params![a.key.root, a.key.origin, a.key.id],
            )
            .map_err(|_| Unavailable)?;
        }
        let inserted = if let Some(status @ (3 | 4)) = proved {
            queue(
                &tx,
                &a.key,
                &a.target,
                &a.path,
                a.boundary,
                if status == 4 { "read" } else { "delivered" },
            )?
        } else {
            false
        };
        tx.commit().map_err(|_| Unavailable)?;
        self.receipt_dirty |= inserted;
        Ok(match proved {
            Some(3) => Some(Proven::Delivered),
            Some(4) => Some(Proven::Read),
            _ => None,
        })
    }

    pub(super) fn delivered(
        &mut self,
        id: &str,
        reporter: &str,
        now: u64,
    ) -> Result<Option<Attempt>, Unavailable> {
        self.prove(id, reporter, now, Proven::Delivered)
    }

    pub(super) fn read(
        &mut self,
        id: &str,
        reporter: &str,
        now: u64,
    ) -> Result<Option<Attempt>, Unavailable> {
        self.prove(id, reporter, now, Proven::Read)
    }

    fn prove(
        &mut self,
        id: &str,
        reporter: &str,
        now: u64,
        proof: Proven,
    ) -> Result<Option<Attempt>, Unavailable> {
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let now = advance(&tx, now)?;
        // Reporter has already been authenticated at the local Pi/native seam.
        let sql = match proof {
            Proven::Delivered => "UPDATE ingress SET state=3 WHERE local_id=?1 AND target=?2 AND boundary>=?3 AND state IN (0,1) RETURNING root,origin,id,path,boundary",
            Proven::Read => "UPDATE ingress SET state=4 WHERE local_id=?1 AND target=?2 AND boundary>=?3 AND state IN (0,1,3) RETURNING root,origin,id,path,boundary",
        };
        let attempt = tx
            .query_row(sql, params![id, reporter, now as i64], |r| {
                let path: String = r.get(3)?;
                let path = serde_json::from_str(&path).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        e.into(),
                    )
                })?;
                Ok(Attempt {
                    key: Key {
                        root: r.get(0)?,
                        origin: r.get(1)?,
                        id: r.get(2)?,
                    },
                    path,
                    target: reporter.to_owned(),
                    local_id: id.to_owned(),
                    boundary: r.get::<_, i64>(4)? as u64,
                })
            })
            .optional()
            .map_err(|_| Unavailable)?;
        let inserted = if let Some(a) = &attempt {
            queue(&tx, &a.key, &a.target, &a.path, a.boundary, proof.as_str())?
        } else {
            false
        };
        tx.commit().map_err(|_| Unavailable)?;
        self.receipt_dirty |= inserted;
        Ok(attempt)
    }
    pub(super) fn submit(
        &mut self,
        scope: &str,
        binding: &crate::relay::store::recipient_receipt::Binding,
        spki: &[u8],
        expires: u64,
        envelope: &[u8],
    ) -> Result<(), Unavailable> {
        let bytes = serde_json::to_vec(binding).map_err(|_| Unavailable)?;
        let boundary = expires.checked_add(CLOCK_SKEW_MS).ok_or(Unavailable)?;
        self.db
            .execute(
                "INSERT INTO relay_submission (scope,id,binding,spki,boundary,envelope) VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    scope,
                    binding.message_id,
                    bytes,
                    spki,
                    i64::try_from(boundary).map_err(|_| Unavailable)?,
                    envelope,
                ],
            )
            .map_err(|_| Unavailable)?;
        Ok(())
    }

    pub(super) fn submission(
        &mut self,
        scope: &str,
        id: &str,
        now: u64,
    ) -> Result<Option<(crate::relay::store::recipient_receipt::Binding, Vec<u8>)>, Unavailable>
    {
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let now = advance(&tx, now)?;
        let value = tx.query_row("SELECT binding,spki FROM relay_submission WHERE scope=?1 AND id=?2 AND boundary>=?3 AND envelope IS NOT NULL",params![scope,id,now as i64], |r| {
            let binding: Vec<u8> = r.get(0)?;
            let binding = serde_json::from_slice(&binding).map_err(|e| rusqlite::Error::FromSqlConversionFailure(0,rusqlite::types::Type::Blob,e.into()))?;
            Ok((binding,r.get(1)?))
        }).optional().map_err(|_| Unavailable)?;
        tx.commit().map_err(|_| Unavailable)?;
        Ok(value)
    }

    pub(super) fn settle_submission(
        &mut self,
        scope: &str,
        id: &str,
        status: &str,
        now: u64,
    ) -> Result<bool, Unavailable> {
        let rank = match status {
            "delivered" => 1,
            "read" => 2,
            "refused" => 3,
            _ => return Ok(false),
        };
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let now = advance(&tx, now)?;
        let changed = tx.execute(
            "UPDATE relay_submission SET proof_state=?1 WHERE scope=?2 AND id=?3 AND boundary>=?4
                AND proof_state<?1 AND envelope IS NOT NULL",
            params![rank,scope,id,now as i64],
        ).map_err(|_| Unavailable)? == 1;
        tx.commit().map_err(|_| Unavailable)?;
        Ok(changed)
    }

    pub(super) fn queue(
        &mut self,
        key: &Key,
        target: &str,
        path: &PathTaken,
        boundary: u64,
        status: &str,
        now: u64,
    ) -> Result<(), Unavailable> {
        let tx = self.db.transaction().map_err(|_| Unavailable)?;
        let inserted =
            advance(&tx, now)? <= boundary && queue(&tx, key, target, path, boundary, status)?;
        tx.commit().map_err(|_| Unavailable)?;
        self.receipt_dirty |= inserted;
        Ok(())
    }

    pub(super) fn receipts(
        &self,
        scope: &str,
        now: u64,
    ) -> Result<Vec<PendingReceipt>, Unavailable> {
        let now = i64::try_from(now).map_err(|_| Unavailable)?;
        let mut stmt = self
            .db
            .prepare(
                "SELECT seq,route,status,attempts FROM receipt_outbox
            WHERE scope=?1 AND boundary>=max(?2,(SELECT floor FROM meta))
              AND next_try<=max(?2,(SELECT floor FROM meta)) ORDER BY next_try,seq LIMIT 4",
            )
            .map_err(|_| Unavailable)?;
        let rows = stmt
            .query_map(params![scope, now], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, u32>(3)?,
                ))
            })
            .map_err(|_| Unavailable)?;
        rows.map(|r| {
            let (seq, route, status, attempts) = r.map_err(|_| Unavailable)?;
            Ok(PendingReceipt {
                seq,
                route: serde_json::from_str(&route).map_err(|_| Unavailable)?,
                status,
                attempts,
            })
        })
        .collect()
    }

    pub(super) fn next_receipt(&self, scope: &str, now: u64) -> Result<Option<u64>, Unavailable> {
        // If the persisted clock is ahead and a row is already due under it,
        // let the scheduler run now rather than waiting for wall time to catch up.
        self.db
            .query_row(
                "SELECT min(CASE WHEN next_try<=(SELECT floor FROM meta) THEN ?2 ELSE next_try END)
            FROM receipt_outbox WHERE scope=?1 AND boundary>=max(?2,(SELECT floor FROM meta))
              AND next_try<=boundary",
                params![scope, i64::try_from(now).map_err(|_| Unavailable)?],
                |r| r.get::<_, Option<i64>>(0),
            )
            .map(|due| due.map(|ms| ms as u64))
            .map_err(|_| Unavailable)
    }

    // Reserve the next attempt before calling the relay. Transport loss can
    // hide an ack; a reconnect retries safely, but not in a tight loop.
    pub(super) fn defer_receipt(
        &mut self,
        scope: &str,
        receipt: &PendingReceipt,
        now: u64,
    ) -> Result<bool, Unavailable> {
        let delay = (100_i64 << receipt.attempts.min(9)).min(30_000);
        let now = i64::try_from(now).map_err(|_| Unavailable)?;
        self.db
            .execute(
                "UPDATE receipt_outbox SET attempts=min(attempts+1,10),
             next_try=min(9223372036854775807-?4,max(?3,(SELECT floor FROM meta)))+?4
             WHERE seq=?1 AND scope=?2 AND boundary>=max(?3,(SELECT floor FROM meta))",
                params![receipt.seq, scope, now, delay],
            )
            .map(|n| n != 0)
            .map_err(|_| Unavailable)
    }

    pub(super) fn ack(&mut self, scope: &str, receipt: &PendingReceipt) -> Result<(), Unavailable> {
        let route = serde_json::to_string(&receipt.route).map_err(|_| Unavailable)?;
        self.db
            .execute(
                "DELETE FROM receipt_outbox WHERE seq=?1 AND scope=?2 AND route=?3 AND status=?4",
                params![receipt.seq, scope, route, receipt.status],
            )
            .map_err(|_| Unavailable)?;
        Ok(())
    }
}

pub(super) struct PendingReceipt {
    pub(super) seq: i64,
    attempts: u32,
    pub(super) route: (Key, String, PathTaken),
    pub(super) status: String,
}

fn queue(
    tx: &Transaction<'_>,
    key: &Key,
    target: &str,
    path: &PathTaken,
    boundary: u64,
    status: &str,
) -> Result<bool, Unavailable> {
    let PathTaken::Relay {
        scope, commitment, ..
    } = path
    else {
        return Ok(false);
    };
    if !matches!(status, "delivered" | "read" | "refused") {
        return Ok(false);
    }
    let route = serde_json::to_string(&(key, target, path)).map_err(|_| Unavailable)?;
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO receipt_outbox(scope,origin,id,status,commitment,route,boundary,next_try)
         SELECT ?1,?2,?3,?4,?5,?6,?7,floor FROM meta WHERE floor<=?7",
        params![
            scope,
            key.origin,
            key.id,
            status,
            commitment.as_slice(),
            route,
            boundary as i64
        ],
    )
    .map_err(|_| Unavailable)?;
    if inserted == 0 {
        return Ok(false);
    }
    let dropped = tx.execute("DELETE FROM receipt_outbox WHERE seq IN (SELECT seq FROM receipt_outbox ORDER BY seq DESC LIMIT -1 OFFSET 1024)", []).map_err(|_| Unavailable)?;
    if dropped != 0 {
        eprintln!("intercom: durable relay receipt outbox full; oldest receipt evicted");
    }
    Ok(true)
}

fn origin_has_room(tx: &Transaction<'_>, key: &Key, now: u64) -> Result<bool, Unavailable> {
    tx.query_row(
        "SELECT count(*), coalesce(max(id=?3),0) FROM (
            SELECT id FROM ingress WHERE root=?1 AND origin=?2 AND boundary>=?4
            UNION SELECT id FROM relay_open WHERE root=?1 AND origin=?2 AND boundary>=?4)",
        params![key.root, key.origin, key.id, now as i64],
        |r| Ok(r.get::<_, i64>(1)? != 0 || r.get::<_, i64>(0)? < PER_ORIGIN),
    )
    .map_err(|_| Unavailable)
}

fn advance(tx: &Transaction<'_>, now: u64) -> Result<u64, Unavailable> {
    advance_floor(tx, now, true)
}

// `jumps` is whether a step of the floor may be recorded as a forward jump.
fn advance_floor(tx: &Transaction<'_>, now: u64, jumps: bool) -> Result<u64, Unavailable> {
    let now = i64::try_from(now).map_err(|_| Unavailable)?;
    let previous: i64 = tx
        .query_row("SELECT floor FROM meta WHERE id=1", [], |r| r.get(0))
        .map_err(|_| Unavailable)?;
    let floor = previous.max(now);
    if floor > previous {
        let jump = floor - previous;
        // The initial epoch is not a jump. Status reports only the largest
        // forward delta over the clock-skew allowance, never an identity or
        // the persisted absolute clock.
        tx.execute(
            "UPDATE meta SET floor=?1, forward_jump=max(forward_jump,?2) WHERE id=1",
            params![
                floor,
                if jumps && previous != 0 && jump > CLOCK_SKEW_MS as i64 {
                    jump
                } else {
                    0
                }
            ],
        )
        .map_err(|_| Unavailable)?;
    }
    tx.execute("DELETE FROM ingress WHERE rowid IN (SELECT rowid FROM ingress WHERE state<>0 AND boundary<?1 ORDER BY boundary LIMIT ?2)", params![floor, GC_BATCH]).map_err(|_| Unavailable)?;
    tx.execute("DELETE FROM receipt_outbox WHERE seq IN (SELECT seq FROM receipt_outbox WHERE boundary<?1 ORDER BY seq LIMIT ?2)", params![floor,GC_BATCH]).map_err(|_| Unavailable)?;
    tx.execute("DELETE FROM relay_submission WHERE rowid IN (SELECT rowid FROM relay_submission WHERE boundary<?1 ORDER BY boundary LIMIT ?2)", params![floor,GC_BATCH]).map_err(|_| Unavailable)?;
    tx.execute("DELETE FROM relay_open WHERE rowid IN (SELECT rowid FROM relay_open WHERE boundary<?1 ORDER BY boundary LIMIT ?2)", params![floor, GC_BATCH]).map_err(|_| Unavailable)?;
    u64::try_from(floor).map_err(|_| Unavailable)
}

pub(super) fn private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let file = options.open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "ingress state must be private",
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    options.open(path)
}

#[cfg(test)]
mod tests;
