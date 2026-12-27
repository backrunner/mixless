//! Disposable, bounded cold-pair costs; exact f32 bits survive reopening.
use super::*;
use std::collections::HashMap;

const MAX_PAIRS: usize = 20_000;
// Keep SQLite parameter counts well below the 999 legacy bind limit.
const READ_BATCH: usize = 500;
const WRITE_BATCH: usize = 250;

fn placeholders(count: usize, start: usize) -> String {
    let mut sql = String::with_capacity(count * 5);
    for i in 0..count {
        if i > 0 {
            sql.push(',');
        }
        sql.push('?');
        sql.push_str(&(start + i).to_string());
    }
    sql
}

impl Library {
    pub fn load_pair_costs(&self, keys: &[String]) -> Result<Vec<Option<f32>>, LibraryError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.conn.lock().expect("library mutex");
        let tx = conn.transaction()?;
        let mut found: HashMap<String, rusqlite::types::Value> = HashMap::new();
        for chunk in keys.chunks(READ_BATCH) {
            let sql = format!(
                "SELECT cache_key, cost_bits FROM pair_costs WHERE cache_key IN ({})",
                placeholders(chunk.len(), 1)
            );
            let mut stmt = tx.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let raw: rusqlite::types::Value = row.get(1)?;
                found.insert(key, raw);
            }
        }
        let mut values = Vec::with_capacity(keys.len());
        let mut hits: Vec<&str> = Vec::new();
        let mut bad: Vec<&str> = Vec::new();
        for key in keys {
            let raw = found.get(key.as_str());
            let value = raw
                .and_then(|v| match v {
                    rusqlite::types::Value::Integer(bits) => {
                        u32::try_from(*bits).ok().map(f32::from_bits)
                    }
                    _ => None,
                })
                .filter(|v| v.is_finite() && *v >= 0.);
            if value.is_some() {
                hits.push(key.as_str());
            } else if raw.is_some() {
                bad.push(key.as_str());
            }
            values.push(value);
        }
        if !bad.is_empty() {
            for chunk in bad.chunks(READ_BATCH) {
                let sql = format!(
                    "DELETE FROM pair_costs WHERE cache_key IN ({})",
                    placeholders(chunk.len(), 1)
                );
                tx.execute(&sql, rusqlite::params_from_iter(chunk.iter().copied()))?;
            }
        }
        if !hits.is_empty() {
            let tick: i64 = tx.query_row(
                "SELECT COALESCE(MAX(last_used),0) FROM pair_costs",
                [],
                |r| r.get(0),
            )?;
            let next_tick = tick + 1;
            for chunk in hits.chunks(READ_BATCH) {
                let sql = format!(
                    "UPDATE pair_costs SET last_used=?1 WHERE cache_key IN ({})",
                    placeholders(chunk.len(), 2)
                );
                let mut params_vec: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(chunk.len() + 1);
                params_vec.push(rusqlite::types::Value::Integer(next_tick));
                for &k in chunk {
                    params_vec.push(rusqlite::types::Value::Text(k.to_owned()));
                }
                tx.execute(&sql, rusqlite::params_from_iter(params_vec))?;
            }
        }
        tx.commit()?;
        Ok(values)
    }

    pub fn save_pair_costs(&self, entries: &[(String, f32)]) -> Result<(), LibraryError> {
        let valid: Vec<(&str, i64)> = entries
            .iter()
            .filter(|(_, c)| c.is_finite() && *c >= 0.)
            .map(|(k, c)| (k.as_str(), c.to_bits() as i64))
            .collect();
        if valid.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().expect("library mutex");
        let tx = conn.transaction()?;
        let tick: i64 = tx.query_row(
            "SELECT COALESCE(MAX(last_used),0) FROM pair_costs",
            [],
            |r| r.get(0),
        )?;
        let mut offset = 0usize;
        for chunk in valid.chunks(WRITE_BATCH) {
            let mut sql =
                String::from("INSERT INTO pair_costs(cache_key,cost_bits,last_used) VALUES ");
            let mut params_vec: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() * 3);
            for (j, &(key, bits)) in chunk.iter().enumerate() {
                if j > 0 {
                    sql.push(',');
                }
                let base = j * 3 + 1;
                sql.push_str(&format!("(?{base},?{},?{})", base + 1, base + 2));
                params_vec.push(rusqlite::types::Value::Text(key.to_owned()));
                params_vec.push(rusqlite::types::Value::Integer(bits));
                params_vec.push(rusqlite::types::Value::Integer(
                    tick + (offset + j) as i64 + 1,
                ));
            }
            sql.push_str(
                " ON CONFLICT(cache_key) DO UPDATE SET cost_bits=excluded.cost_bits,last_used=excluded.last_used",
            );
            tx.execute(&sql, rusqlite::params_from_iter(params_vec))?;
            offset += chunk.len();
        }
        tx.execute("DELETE FROM pair_costs WHERE cache_key NOT IN (SELECT cache_key FROM pair_costs ORDER BY last_used DESC LIMIT ?1)", [MAX_PAIRS as i64])?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_reopening_and_invalid_values_are_safe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        let lib = Library::open(&path).unwrap();
        lib.conn
            .lock()
            .unwrap()
            .execute_batch("DROP TABLE pair_costs; PRAGMA user_version=4;")
            .unwrap();
        drop(lib);
        let lib = Library::open(&path).unwrap();
        let cost = f32::from_bits(0x3f123456);
        lib.save_pair_costs(&[
            ("valid".into(), cost),
            ("nan".into(), f32::NAN),
            ("negative".into(), -1.),
        ])
        .unwrap();
        lib.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO pair_costs(cache_key,cost_bits,last_used) VALUES ('bad',?1,0)",
                [f32::INFINITY.to_bits() as i64],
            )
            .unwrap();
        drop(lib);
        let lib = Library::open(&path).unwrap();
        let keys = ["valid", "nan", "negative", "bad", "missing"].map(str::to_owned);
        let values = lib.load_pair_costs(&keys).unwrap();
        assert_eq!(values[0].unwrap().to_bits(), cost.to_bits());
        assert!(values[1..].iter().all(Option::is_none));
        assert_eq!(
            lib.conn
                .lock()
                .unwrap()
                .query_row("SELECT count(*) FROM pair_costs", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn retention_preserves_recently_read_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(&dir.path().join("library.db")).unwrap();
        let entries: Vec<_> = (0..MAX_PAIRS).map(|i| (i.to_string(), i as f32)).collect();
        lib.save_pair_costs(&entries).unwrap();
        lib.load_pair_costs(&["0".into()]).unwrap();
        lib.save_pair_costs(&[("new".into(), 1.)]).unwrap();
        assert_eq!(
            lib.load_pair_costs(&["0".into(), "1".into(), "new".into()])
                .unwrap(),
            vec![Some(0.), None, Some(1.)]
        );
    }

    #[test]
    fn batched_load_and_save_handle_large_sets_duplicates_and_empty_queries() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(&dir.path().join("library.db")).unwrap();
        assert_eq!(lib.load_pair_costs(&[]).unwrap(), Vec::<Option<f32>>::new());
        lib.save_pair_costs(&[]).unwrap();

        let entries: Vec<_> = (0..1200)
            .map(|i| (format!("pair-{i:04}"), i as f32 * 0.125))
            .collect();
        lib.save_pair_costs(&entries).unwrap();

        let mut keys: Vec<String> = (0..1200).map(|i| format!("pair-{i:04}")).collect();
        keys.push("missing".into());
        keys.push("pair-0007".into()); // duplicate lookup
        let loaded = lib.load_pair_costs(&keys).unwrap();
        assert_eq!(loaded.len(), 1202);
        for i in 0..1200 {
            assert_eq!(loaded[i], Some(i as f32 * 0.125));
        }
        assert_eq!(loaded[1200], None);
        assert_eq!(loaded[1201], Some(7. * 0.125));
    }
}
