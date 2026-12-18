//! Exportación de la revisión y de las aplicaciones (CSV con BOM para Excel y HTML autocontenido).

use std::fmt::Write as _;
use std::path::Path;

use anyhow::Result;

use crate::anomaly_store::AnomalyRow;
use crate::review::ReviewRow;
use crate::service::fmt;
use crate::store::ApplicationRow;

fn csv_writer(path: &Path) -> Result<csv::Writer<std::fs::File>> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    f.write_all(b"\xEF\xBB\xBF")?; // BOM UTF-8: Excel abre los acentos bien
    Ok(csv::WriterBuilder::new().delimiter(b';').from_writer(f))
}

fn opt<T: ToString>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_default()
}

/// Fecha Unix (UTC) → texto local `AAAA-MM-DD HH:MM:SS`.
pub fn fmt_unix(secs: Option<i64>) -> String {
    secs.and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

pub fn anomalies_csv(rows: &[AnomalyRow], path: &Path) -> Result<()> {
    let mut w = csv_writer(path)?;
    w.write_record([
        "gravedad", "tipo", "descripcion", "recurso", "usuario", "ruta", "carpeta_padre", "detalle", "sugerencia", "elementos",
        "fecha_carpeta", "primera_vez", "ultima_vez", "estado", "resuelta_el",
    ])?;
    for r in rows {
        let label = r.kind().map(|k| k.label()).unwrap_or("");
        w.write_record([
            r.severity.clone(),
            r.kind.clone(),
            label.to_string(),
            r.share.clone(),
            r.user_folder.clone(),
            r.path.clone(),
            r.parent.clone(),
            r.detail.clone(),
            r.suggestion.clone(),
            r.item_count.to_string(),
            fmt_unix(r.dir_mtime),
            r.first_seen.clone(),
            r.last_seen.clone(),
            if r.active() { "ACTIVA" } else { "RESUELTA" }.into(),
            opt(r.resolved_at.clone()),
        ])?;
    }
    w.flush()?;
    Ok(())
}

pub fn review_csv(rows: &[ReviewRow], path: &Path) -> Result<()> {
    let mut w = csv_writer(path)?;
    w.write_record([
        "caja", "ruta", "usuario", "duplicada", "pdfs", "paginas", "result_id", "empresa_id", "estado_bd", "muestreo_pct",
        "antes_total_files", "antes_total_items_expected", "despues_total_files", "despues_total_items_expected", "delta_paginas",
        "accion", "motivo", "seleccionada", "items_por_pagina", "total_pages_bd", "suma_result_file_pages",
    ])?;
    for r in rows {
        w.write_record([
            r.box_key.clone(),
            r.path.clone(),
            r.user.clone(),
            if r.is_duplicate { "SI" } else { "NO" }.into(),
            r.files_count.to_string(),
            r.pages_total.to_string(),
            opt(r.result_id),
            opt(r.empresa_id),
            opt(r.db_status.clone()),
            opt(r.sample_percent),
            opt(r.before_files),
            opt(r.before_items),
            opt(r.new_files),
            opt(r.new_items),
            opt(r.delta_items()),
            r.action.as_str().into(),
            r.reason.clone(),
            if r.selected { "SI" } else { "NO" }.into(),
            opt(r.items_factor),
            opt(r.db_pages),
            opt(r.file_pages),
        ])?;
    }
    w.flush()?;
    Ok(())
}

pub fn application_csv(rows: &[ApplicationRow], path: &Path) -> Result<()> {
    let mut w = csv_writer(path)?;
    w.write_record([
        "caja", "result_id", "empresa_id", "antes_total_files", "antes_total_items_expected", "esperado_total_files",
        "esperado_total_items_expected", "despues_leido_total_files", "despues_leido_total_items_expected", "resultado", "detalle",
    ])?;
    for r in rows {
        w.write_record([
            r.box_key.clone(),
            r.result_id.to_string(),
            r.empresa_id.to_string(),
            opt(r.before_files),
            opt(r.before_items),
            opt(r.new_files),
            opt(r.new_items),
            opt(r.after_files),
            opt(r.after_items),
            r.outcome.clone(),
            r.detail.clone(),
        ])?;
    }
    w.flush()?;
    Ok(())
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// HTML autocontenido con el antes → después de una aplicación.
pub fn application_html(title: &str, rows: &[ApplicationRow], path: &Path) -> Result<()> {
    let mut h = String::new();
    write!(
        h,
        "<!doctype html><meta charset=utf-8><title>{t}</title><style>body{{font:14px system-ui;margin:24px}}table{{border-collapse:collapse}}\
         td,th{{border:1px solid #ccc;padding:4px 8px;text-align:right}}th{{background:#f0f0f0}}td.l{{text-align:left}}\
         .APLICADA{{background:#e6f6e6}}.CONFLICTO,.ERROR,.OMITIDA{{background:#fdecea}}</style><h2>{t}</h2><table>\
         <tr><th>Caja<th>result_id<th>ANTES files<th>ANTES items<th>DESPUÉS files<th>DESPUÉS items<th>Resultado<th>Detalle</tr>",
        t = esc(title)
    )?;
    for r in rows {
        write!(
            h,
            "<tr class={o}><td class=l>{b}<td>{id}<td>{bf}<td>{bi}<td>{af}<td>{ai}<td class=l>{o}<td class=l>{d}</tr>",
            o = esc(&r.outcome),
            b = esc(&r.box_key),
            id = r.result_id,
            bf = fmt(r.before_files),
            bi = fmt(r.before_items),
            af = fmt(r.after_files),
            ai = fmt(r.after_items),
            d = esc(&r.detail)
        )?;
    }
    h.push_str("</table>");
    std::fs::write(path, h)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::Action;

    #[test]
    fn exporta_csv_y_html() {
        let d = tempfile::tempdir().unwrap();
        let rows = vec![ReviewRow {
            box_key: "N1".into(), box_name: "N1".into(), path: "/p".into(), user: "u".into(), is_duplicate: true,
            files_count: 2, pages_total: 9, result_id: Some(7), empresa_id: Some(1), db_status: Some("COMPLETED".into()),
            sample_percent: None, before_files: None, before_items: Some(1), new_files: Some(2), new_items: Some(9),
            action: Action::Update, reason: "ñ".into(), selected: true, items_factor: Some(1), db_pages: None, file_pages: None,
        }];
        let p = d.path().join("r.csv");
        review_csv(&rows, &p).unwrap();
        let t = std::fs::read(&p).unwrap();
        assert_eq!(&t[..3], b"\xEF\xBB\xBF");
        let s = String::from_utf8_lossy(&t[3..]).into_owned();
        assert!(s.contains("N1;/p;u;SI;2;9;7;1;COMPLETED;;;1;2;9;8;ACTUALIZAR;ñ;SI"), "{s}");

        let apps = vec![ApplicationRow {
            result_id: 7, empresa_id: 1, box_key: "N<1>".into(), before_files: None, before_items: Some(1), new_files: Some(2),
            new_items: Some(9), after_files: Some(2), after_items: Some(9), outcome: "APLICADA".into(), detail: String::new(),
        }];
        application_csv(&apps, &d.path().join("a.csv")).unwrap();
        application_html("t", &apps, &d.path().join("a.html")).unwrap();
        let html = std::fs::read_to_string(d.path().join("a.html")).unwrap();
        assert!(html.contains("N&lt;1&gt;") && html.contains("NULL"));
    }
}
