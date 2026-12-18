//! Persistencia de anomalías en SQLite: histórico con «primera vez visto» y «resuelto».

use anyhow::Result;
use rusqlite::params;

use crate::anomaly::{Anomaly, AnomalyKind};
use crate::store::{now_str, Store};

/// Una anomalía guardada (activa si `resolved_at` es `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnomalyRow {
    pub kind: String,
    pub severity: String,
    pub host: String,
    pub share: String,
    pub path: String,
    pub parent: String,
    pub user_folder: String,
    pub detail: String,
    pub suggestion: String,
    pub item_count: u32,
    pub dir_mtime: Option<i64>,
    pub first_seen: String,
    pub last_seen: String,
    pub resolved_at: Option<String>,
}

impl AnomalyRow {
    pub fn kind(&self) -> Option<AnomalyKind> {
        AnomalyKind::from_code(&self.kind)
    }
    pub fn active(&self) -> bool {
        self.resolved_at.is_none()
    }
}

impl Store {
    /// Guarda las anomalías vistas en el escaneo `run_id`. Si `resolve_shares` trae recursos `(host, share)`
    /// escaneados por completo, lo que ya no aparece en ellos pasa a «resuelto».
    /// Devuelve `(nuevas, resueltas)`.
    pub fn save_anomalies(&mut self, run_id: i64, items: &[Anomaly], resolve_shares: &[(String, String)]) -> Result<(usize, usize)> {
        let now = now_str();
        let tx = self.conn.transaction()?;
        let mut added = 0usize;
        {
            let mut exists = tx.prepare_cached("SELECT resolved_at IS NULL FROM anomalies WHERE kind=?1 AND path=?2")?;
            let mut up = tx.prepare_cached(
                "INSERT INTO anomalies(kind, path, host, share, parent, user_folder, severity, detail, suggestion, item_count, dir_mtime,
                                       first_seen, last_seen, last_run, resolved_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?12,?13,NULL)
                 ON CONFLICT(kind, path) DO UPDATE SET host=excluded.host, share=excluded.share, parent=excluded.parent,
                   user_folder=excluded.user_folder, severity=excluded.severity, detail=excluded.detail,
                   suggestion=excluded.suggestion, item_count=excluded.item_count, dir_mtime=excluded.dir_mtime,
                   last_seen=excluded.last_seen, last_run=excluded.last_run, resolved_at=NULL,
                   first_seen=CASE WHEN anomalies.resolved_at IS NULL THEN anomalies.first_seen ELSE excluded.first_seen END",
            )?;
            for a in items {
                let was_active: Option<bool> = exists.query_row(params![a.kind.code(), a.path], |r| r.get(0)).ok();
                if was_active != Some(true) {
                    added += 1;
                }
                up.execute(params![
                    a.kind.code(),
                    a.path,
                    a.host,
                    a.share,
                    a.parent,
                    a.user_folder,
                    a.severity().as_str(),
                    a.detail,
                    a.suggestion,
                    a.item_count as i64,
                    a.dir_mtime,
                    now,
                    run_id
                ])?;
            }
        }
        let mut resolved = 0usize;
        for (host, share) in resolve_shares {
            resolved += tx.execute(
                "UPDATE anomalies SET resolved_at=?1 WHERE resolved_at IS NULL AND last_run<>?2 AND host=?3 AND share=?4",
                params![now, run_id, host, share],
            )?;
        }
        tx.commit()?;
        Ok((added, resolved))
    }

    /// Todas las anomalías (activas primero, por gravedad y ruta).
    pub fn list_anomalies(&self) -> Result<Vec<AnomalyRow>> {
        let mut st = self.conn.prepare(
            "SELECT kind, severity, host, share, path, parent, user_folder, detail, suggestion, item_count, dir_mtime,
                    first_seen, last_seen, resolved_at
             FROM anomalies
             ORDER BY resolved_at IS NOT NULL,
                      CASE severity WHEN 'alta' THEN 0 WHEN 'media' THEN 1 ELSE 2 END, kind, share, path",
        )?;
        let rows = st.query_map([], |r| {
            Ok(AnomalyRow {
                kind: r.get(0)?,
                severity: r.get(1)?,
                host: r.get(2)?,
                share: r.get(3)?,
                path: r.get(4)?,
                parent: r.get(5)?,
                user_folder: r.get(6)?,
                detail: r.get(7)?,
                suggestion: r.get(8)?,
                item_count: r.get::<_, i64>(9)? as u32,
                dir_mtime: r.get(10)?,
                first_seen: r.get(11)?,
                last_seen: r.get(12)?,
                resolved_at: r.get(13)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Conteo de anomalías activas por tipo (código → cantidad).
    pub fn anomaly_counts(&self) -> Result<Vec<(String, u32)>> {
        let mut st = self.conn.prepare("SELECT kind, COUNT(*) FROM anomalies WHERE resolved_at IS NULL GROUP BY kind ORDER BY kind")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u32)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn an(kind: AnomalyKind, share: &str, path: &str) -> Anomaly {
        let mut a = Anomaly::new(kind, r"\\srv", share, path);
        a.detail = "d".into();
        a
    }

    #[test]
    fn historial_de_anomalias() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open(&d.path().join("t.db")).unwrap();
        let g1 = (r"\\srv".to_string(), "g1".to_string());
        let g2 = (r"\\srv".to_string(), "g2".to_string());

        let r1 = st.begin_run().unwrap();
        let v1 = vec![an(AnomalyKind::CajaVacia, "g1", "a"), an(AnomalyKind::CajaVacia, "g1", "b"), an(AnomalyKind::NivelExtra, "g2", "c")];
        assert_eq!(st.save_anomalies(r1, &v1, &[g1.clone(), g2.clone()]).unwrap(), (3, 0));
        let first = st.list_anomalies().unwrap().iter().find(|r| r.path == "a").unwrap().first_seen.clone();

        // Segundo escaneo: "b" se corrigió, g2 no se escaneó completo (su anomalía sigue activa), "a" sigue.
        let r2 = st.begin_run().unwrap();
        let v2 = vec![an(AnomalyKind::CajaVacia, "g1", "a")];
        assert_eq!(st.save_anomalies(r2, &v2, std::slice::from_ref(&g1)).unwrap(), (0, 1));
        let rows = st.list_anomalies().unwrap();
        assert_eq!(rows.iter().filter(|r| r.active()).count(), 2);
        assert!(!rows.iter().find(|r| r.path == "b").unwrap().active());
        assert!(rows.iter().find(|r| r.path == "c").unwrap().active());
        assert_eq!(rows.iter().find(|r| r.path == "a").unwrap().first_seen, first);
        assert_eq!(st.anomaly_counts().unwrap(), vec![("CAJA_VACIA".to_string(), 1), ("NIVEL_EXTRA".to_string(), 1)]);

        // "b" reaparece: vuelve a estar activa y cuenta como nueva.
        let r3 = st.begin_run().unwrap();
        let v3 = vec![an(AnomalyKind::CajaVacia, "g1", "a"), an(AnomalyKind::CajaVacia, "g1", "b")];
        assert_eq!(st.save_anomalies(r3, &v3, &[g1]).unwrap().0, 1);
        assert!(st.list_anomalies().unwrap().iter().find(|r| r.path == "b").unwrap().active());
        let _ = Path::new("");
    }
}
