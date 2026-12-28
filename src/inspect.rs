use std::collections::HashMap;

use crate::error::{DbError, Result};
use crate::index::{BPlusTree, btree::PAGE_TYPE_BTREE_INTERNAL, btree::PAGE_TYPE_BTREE_LEAF};
use crate::storage::slotted_page::PAGE_TYPE_SLOTTED_DATA;
use crate::storage::{Database, DbHeader, PAGE_SIZE, PageId, SlottedPage};

/// Renderiza las estadísticas globales del motor y del Buffer Pool LRU (`.stats`).
pub fn render_stats(db: &Database) -> String {
    let pager = db.pager();
    let stats = pager.stats();
    let total_reads = stats.hits + stats.misses;
    let hit_rate = if total_reads > 0 {
        (stats.hits as f64 / total_reads as f64) * 100.0
    } else {
        100.0
    };

    let tables = db.table_names();
    let index_count: usize = tables
        .iter()
        .filter_map(|t| db.catalog().get_schema(t))
        .map(|s| s.indexes.len())
        .sum();
    let size_kib = (u64::from(pager.page_count()) * PAGE_SIZE as u64) as f64 / 1024.0;
    let tx_status = if db.in_transaction() {
        "ACTIVA (NO-STEAL)"
    } else {
        "inactiva (auto-commit WAL)"
    };

    format!(
        "=== miniDB Rayos X: Estadísticas ===\n\
         Almacenamiento : {} páginas × {} B ({size_kib:.1} KiB)\n\
         Objetos        : {} tabla(s), {} índice(s) B+ Tree, {} clave(s) KV\n\
         Transacción    : {tx_status}\n\
         Buffer Pool LRU: {}/{} páginas en RAM ({} sucias)\n\
         Rendimiento LRU: hits={}, misses={}, acierto={hit_rate:.1}%, evictions={} (dirty={})",
        pager.page_count(),
        PAGE_SIZE,
        tables.len(),
        index_count,
        db.kv_len(),
        pager.cached_page_count(),
        pager.cache_capacity(),
        pager.dirty_page_count(),
        stats.hits,
        stats.misses,
        stats.evictions,
        stats.dirty_evictions,
    )
}

/// Renderiza un mapa visual página por página del archivo `.db` (`.pages`).
pub fn render_pages(db: &mut Database) -> Result<String> {
    let mut owners: HashMap<PageId, String> = HashMap::new();
    owners.insert(0, "Header".into());

    for &pid in db.kv_page_chain() {
        owners.insert(pid, "KV Store".into());
    }
    for &pid in db.catalog().catalog_pages() {
        owners.insert(pid, "Catalog".into());
    }

    // Recolectar propiedad de páginas de tablas y raíces de índices antes de tomar `&mut Pager`.
    let mut index_roots: Vec<(String, PageId)> = Vec::new();
    for (schema, pages) in db.catalog().table_page_ownership() {
        for &pid in pages {
            owners.insert(pid, format!("Table '{}'", schema.name));
        }
        for idx in &schema.indexes {
            let col_name = &schema.columns[idx.column_index].name;
            let label = format!("Index '{}' ({}.{})", idx.name, schema.name, col_name);
            index_roots.push((label, idx.root_page));
        }
    }

    let pager = db.pager_mut();
    for (label, root_page) in index_roots {
        for pid in BPlusTree::collect_pages(pager, root_page)? {
            owners.insert(pid, label.clone());
        }
    }

    let page_count = pager.page_count();
    let mut out =
        format!("=== miniDB Rayos X: Mapa de Páginas ({page_count} × {PAGE_SIZE} B) ===\n");

    for pid in 0..page_count {
        let owner = owners
            .get(&pid)
            .map(String::as_str)
            .unwrap_or("Libre / Sin asignar");
        let data = *pager.read_page(pid)?.data();

        if pid == 0 {
            let hdr = DbHeader::read_from_page(&data)?;
            out.push_str(&format!(
                "P{pid:03} | Header  | MINIDB01 v{} | {}B | pages={} | kv=P{} | catalog=P{}\n",
                hdr.version, hdr.page_size, hdr.page_count, hdr.first_data_page, hdr.catalog_page
            ));
            continue;
        }

        let summary = match data[0] {
            PAGE_TYPE_SLOTTED_DATA => describe_slotted_page(&data),
            PAGE_TYPE_BTREE_LEAF | PAGE_TYPE_BTREE_INTERNAL => BPlusTree::describe_page(&data)?,
            0 => "Vacía   | página inicializada en ceros".into(),
            other => format!("Desconocida (tipo={other})"),
        };

        out.push_str(&format!("P{pid:03} | {summary} | {owner}\n"));
    }

    Ok(out.trim_end().to_string())
}

/// Dibuja en ASCII el B+ Tree real almacenado en disco para `table.column` (`.btree`).
pub fn render_btree(db: &mut Database, table_name: &str, col_name: &str) -> Result<String> {
    let schema = db
        .catalog()
        .get_schema(table_name)
        .ok_or_else(|| DbError::ExecutionError(format!("la tabla '{table_name}' no existe")))?;
    let (col_idx, col_schema) = schema.find_column(col_name).ok_or_else(|| {
        DbError::ExecutionError(format!(
            "la columna '{col_name}' no existe en la tabla '{}'",
            schema.name
        ))
    })?;
    let idx = schema.find_index_for_column(col_idx).ok_or_else(|| {
        DbError::ExecutionError(format!(
            "la columna '{}.{}' no tiene índice B+ Tree (usa CREATE INDEX primero)",
            schema.name, col_schema.name
        ))
    })?;

    let title = format!(
        "=== miniDB Rayos X: Índice '{}' en {}.{} ===",
        idx.name, schema.name, col_schema.name
    );
    let root_page = idx.root_page;
    let tree = BPlusTree::render_ascii(db.pager_mut(), root_page)?;
    Ok(format!("{title}\n{tree}"))
}

fn describe_slotted_page(buf: &[u8; PAGE_SIZE]) -> String {
    let live = SlottedPage::live_count(buf);
    let total_slots = SlottedPage::slot_count(buf);
    let contiguous_free = SlottedPage::contiguous_free_space(buf);
    let reclaimable_free = SlottedPage::reclaimable_free_space(buf);
    let frag = reclaimable_free.saturating_sub(contiguous_free);
    let used_bytes = PAGE_SIZE.saturating_sub(reclaimable_free);
    let used_pct = (used_bytes * 100) / PAGE_SIZE;
    let bar = occupancy_bar(used_pct);
    let next = SlottedPage::next_page(buf);
    format!(
        "Slotted | {bar} {used_pct:>3}% | slots={live}/{total_slots} | libre={contiguous_free}B | frag={frag}B | next=P{next}"
    )
}

fn occupancy_bar(used_pct: usize) -> String {
    let filled = (used_pct.min(100) + 5) / 10;
    let empty = 10usize.saturating_sub(filled);
    format!("[{}{}]", "#".repeat(filled), ".".repeat(empty))
}
