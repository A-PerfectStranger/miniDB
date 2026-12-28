use std::collections::HashSet;

use crate::error::{DbError, Result};
use crate::storage::{PAGE_SIZE, PageId, Pager, RecordId};

/// Tipo de página para un nodo hoja del B+ Tree.
pub const PAGE_TYPE_BTREE_LEAF: u8 = 2;

/// Tipo de página para un nodo interno del B+ Tree.
pub const PAGE_TYPE_BTREE_INTERNAL: u8 = 3;

const BTREE_HEADER_SIZE: usize = 16;
const MAX_DEPTH: usize = 64;
const INDEX_KEY_SIZE: usize = 14; // i64 (8) + page_id u32 (4) + slot_id u16 (2)
const CHILD_PTR_SIZE: usize = 4; // PageId (u32)

/// Capacidad máxima de entradas por hoja en una página de 4 KiB: (4096 - 16) / 14 = 291.
pub const DEFAULT_MAX_LEAF_KEYS: usize = (PAGE_SIZE - BTREE_HEADER_SIZE) / INDEX_KEY_SIZE;

/// Capacidad máxima de separadores por nodo interno en 4 KiB: (4096 - 16 - 4) / 18 = 226.
pub const DEFAULT_MAX_INTERNAL_KEYS: usize =
    (PAGE_SIZE - BTREE_HEADER_SIZE - CHILD_PTR_SIZE) / (INDEX_KEY_SIZE + CHILD_PTR_SIZE);

/// Clave compuesta ordenada `(key, page_id, slot_id)`.
///
/// Incluir el [`RecordId`] dentro de la clave hace que cada entrada en el B+ Tree
/// sea única incluso en índices secundarios con valores repetidos (por ejemplo,
/// múltiples usuarios con `age = 25`), sin necesitar listas de desbordamiento aparte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct IndexKey {
    pub key: i64,
    pub page_id: PageId,
    pub slot_id: u16,
}

impl IndexKey {
    pub fn new(key: i64, rid: RecordId) -> Self {
        Self {
            key,
            page_id: rid.page_id,
            slot_id: rid.slot_id,
        }
    }

    pub fn record_id(self) -> RecordId {
        RecordId {
            page_id: self.page_id,
            slot_id: self.slot_id,
        }
    }

    fn min_for(key: i64) -> Self {
        Self {
            key,
            page_id: 0,
            slot_id: 0,
        }
    }

    fn write_to(self, buf: &mut [u8]) {
        buf[0..8].copy_from_slice(&self.key.to_le_bytes());
        buf[8..12].copy_from_slice(&self.page_id.to_le_bytes());
        buf[12..14].copy_from_slice(&self.slot_id.to_le_bytes());
    }

    fn read_from(buf: &[u8]) -> Self {
        let key = i64::from_le_bytes(buf[0..8].try_into().unwrap());
        let page_id = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let slot_id = u16::from_le_bytes(buf[12..14].try_into().unwrap());
        Self {
            key,
            page_id,
            slot_id,
        }
    }
}

/// Rango de búsqueda sobre claves `i64` para consultas por igualdad o intervalo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyRange {
    /// Cota inferior: `Some((valor, inclusivo))` o `None` para `-∞`.
    pub min: Option<(i64, bool)>,
    /// Cota superior: `Some((valor, inclusivo))` o `None` para `+∞`.
    pub max: Option<(i64, bool)>,
}

impl KeyRange {
    pub fn eq(value: i64) -> Self {
        Self {
            min: Some((value, true)),
            max: Some((value, true)),
        }
    }

    pub fn is_empty(&self) -> bool {
        match (self.min, self.max) {
            (Some((lo, lo_inc)), Some((hi, hi_inc))) => {
                lo > hi || (lo == hi && !(lo_inc && hi_inc))
            }
            _ => false,
        }
    }

    pub fn matches(&self, value: i64) -> bool {
        if let Some((lo, inc)) = self.min
            && (value < lo || (!inc && value == lo))
        {
            return false;
        }
        if let Some((hi, inc)) = self.max
            && (value > hi || (!inc && value == hi))
        {
            return false;
        }
        true
    }

    pub fn exceeds_upper(&self, value: i64) -> bool {
        match self.max {
            Some((hi, true)) => value > hi,
            Some((hi, false)) => value >= hi,
            None => false,
        }
    }
}

#[derive(Debug)]
struct LeafNode {
    next_leaf: PageId,
    prev_leaf: PageId,
    entries: Vec<IndexKey>,
}

impl LeafNode {
    fn new_empty() -> Self {
        Self {
            next_leaf: 0,
            prev_leaf: 0,
            entries: Vec::new(),
        }
    }

    fn read(buf: &[u8; PAGE_SIZE]) -> Result<Self> {
        if buf[0] != PAGE_TYPE_BTREE_LEAF {
            return Err(DbError::CorruptData(format!(
                "se esperaba nodo hoja B+ Tree (tipo {PAGE_TYPE_BTREE_LEAF}), se encontró {}",
                buf[0]
            )));
        }
        let count = usize::from(u16::from_le_bytes([buf[2], buf[3]]));
        if count > DEFAULT_MAX_LEAF_KEYS {
            return Err(DbError::CorruptData(format!(
                "nodo hoja B+ Tree corrupto: count={count} excede el máximo ({DEFAULT_MAX_LEAF_KEYS})"
            )));
        }
        let next_leaf = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let prev_leaf = u32::from_le_bytes(buf[8..12].try_into().unwrap());

        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let offset = BTREE_HEADER_SIZE + i * INDEX_KEY_SIZE;
            entries.push(IndexKey::read_from(&buf[offset..offset + INDEX_KEY_SIZE]));
        }

        Ok(Self {
            next_leaf,
            prev_leaf,
            entries,
        })
    }

    fn write(&self, buf: &mut [u8; PAGE_SIZE]) {
        debug_assert!(self.entries.len() <= DEFAULT_MAX_LEAF_KEYS);
        buf.fill(0);
        buf[0] = PAGE_TYPE_BTREE_LEAF;
        buf[2..4].copy_from_slice(&(self.entries.len() as u16).to_le_bytes());
        buf[4..8].copy_from_slice(&self.next_leaf.to_le_bytes());
        buf[8..12].copy_from_slice(&self.prev_leaf.to_le_bytes());
        for (i, entry) in self.entries.iter().enumerate() {
            let offset = BTREE_HEADER_SIZE + i * INDEX_KEY_SIZE;
            entry.write_to(&mut buf[offset..offset + INDEX_KEY_SIZE]);
        }
    }
}

#[derive(Debug)]
struct InternalNode {
    keys: Vec<IndexKey>,
    /// Siempre tiene exactamente `keys.len() + 1` punteros a hijos.
    children: Vec<PageId>,
}

impl InternalNode {
    fn read(buf: &[u8; PAGE_SIZE]) -> Result<Self> {
        if buf[0] != PAGE_TYPE_BTREE_INTERNAL {
            return Err(DbError::CorruptData(format!(
                "se esperaba nodo interno B+ Tree (tipo {PAGE_TYPE_BTREE_INTERNAL}), se encontró {}",
                buf[0]
            )));
        }
        let key_count = usize::from(u16::from_le_bytes([buf[2], buf[3]]));
        if key_count > DEFAULT_MAX_INTERNAL_KEYS {
            return Err(DbError::CorruptData(format!(
                "nodo interno B+ Tree corrupto: key_count={key_count} excede el máximo ({DEFAULT_MAX_INTERNAL_KEYS})"
            )));
        }

        let mut keys = Vec::with_capacity(key_count);
        let mut children = Vec::with_capacity(key_count + 1);
        let mut offset = BTREE_HEADER_SIZE;

        children.push(u32::from_le_bytes(
            buf[offset..offset + 4].try_into().unwrap(),
        ));
        offset += CHILD_PTR_SIZE;

        for _ in 0..key_count {
            keys.push(IndexKey::read_from(&buf[offset..offset + INDEX_KEY_SIZE]));
            offset += INDEX_KEY_SIZE;
            children.push(u32::from_le_bytes(
                buf[offset..offset + 4].try_into().unwrap(),
            ));
            offset += CHILD_PTR_SIZE;
        }

        Ok(Self { keys, children })
    }

    fn write(&self, buf: &mut [u8; PAGE_SIZE]) {
        debug_assert!(self.keys.len() <= DEFAULT_MAX_INTERNAL_KEYS);
        debug_assert_eq!(self.children.len(), self.keys.len() + 1);
        buf.fill(0);
        buf[0] = PAGE_TYPE_BTREE_INTERNAL;
        buf[2..4].copy_from_slice(&(self.keys.len() as u16).to_le_bytes());

        let mut offset = BTREE_HEADER_SIZE;
        buf[offset..offset + 4].copy_from_slice(&self.children[0].to_le_bytes());
        offset += CHILD_PTR_SIZE;

        for i in 0..self.keys.len() {
            self.keys[i].write_to(&mut buf[offset..offset + INDEX_KEY_SIZE]);
            offset += INDEX_KEY_SIZE;
            buf[offset..offset + 4].copy_from_slice(&self.children[i + 1].to_le_bytes());
            offset += CHILD_PTR_SIZE;
        }
    }
}

/// Índice **B+ Tree** persistido directamente en páginas de 4 KiB del [`Pager`].
///
/// Características:
/// - **Búsquedas puntuales `O(log N)`** descendiendo desde la raíz a la hoja.
/// - **Escaneos por rango eficientes** gracias a la lista enlazada de hojas (`next_leaf`).
/// - **Soporte nativo de claves repetidas** (índices secundarios) mediante [`IndexKey`].
/// - **Divisiones automáticas** (*splits*) de hojas, nodos internos y raíz.
pub struct BPlusTree;

impl BPlusTree {
    /// Crea un B+ Tree vacío reservando su página raíz (una hoja vacía) en `pager`.
    pub fn create(pager: &mut Pager) -> Result<PageId> {
        let root_id = pager.allocate_page()?;
        let root_page = pager.read_page_mut(root_id)?;
        LeafNode::new_empty().write(root_page.data_mut());
        Ok(root_id)
    }

    /// Inserta `(key, rid)` en el árbol. Devuelve el (posiblemente nuevo) `root_page`
    /// si la raíz se dividió y el árbol creció un nivel de altura.
    pub fn insert(pager: &mut Pager, root_page: PageId, key: i64, rid: RecordId) -> Result<PageId> {
        Self::insert_with_limits(
            pager,
            root_page,
            IndexKey::new(key, rid),
            DEFAULT_MAX_LEAF_KEYS,
            DEFAULT_MAX_INTERNAL_KEYS,
        )
    }

    /// Variante parametrizada con límites máximos por nodo (útil para probar splits profundos).
    pub fn insert_with_limits(
        pager: &mut Pager,
        root_page: PageId,
        entry: IndexKey,
        max_leaf_keys: usize,
        max_internal_keys: usize,
    ) -> Result<PageId> {
        let max_leaf = max_leaf_keys.clamp(2, DEFAULT_MAX_LEAF_KEYS);
        let max_internal = max_internal_keys.clamp(2, DEFAULT_MAX_INTERNAL_KEYS);

        if let Some((promoted, right_page)) =
            insert_recursive(pager, root_page, entry, max_leaf, max_internal, 1)?
        {
            let new_root_id = pager.allocate_page()?;
            let new_root = InternalNode {
                keys: vec![promoted],
                children: vec![root_page, right_page],
            };
            new_root.write(pager.read_page_mut(new_root_id)?.data_mut());
            return Ok(new_root_id);
        }

        Ok(root_page)
    }

    /// Elimina la entrada exacta `(key, rid)` de su hoja. Devuelve `true` si existía.
    pub fn delete(pager: &mut Pager, root_page: PageId, key: i64, rid: RecordId) -> Result<bool> {
        let target = IndexKey::new(key, rid);
        let leaf_id = find_leaf_page(pager, root_page, Some(target))?;
        let mut leaf = LeafNode::read(pager.read_page(leaf_id)?.data())?;
        if let Ok(pos) = leaf.entries.binary_search(&target) {
            leaf.entries.remove(pos);
            leaf.write(pager.read_page_mut(leaf_id)?.data_mut());
            return Ok(true);
        }
        Ok(false)
    }

    /// Busca todos los [`RecordId`] asociados a `key` en tiempo `O(log N + k)`.
    pub fn search_eq(pager: &mut Pager, root_page: PageId, key: i64) -> Result<Vec<RecordId>> {
        Self::search_range(pager, root_page, KeyRange::eq(key))
    }

    /// Busca todos los [`RecordId`] dentro de `range` descendiendo en `O(log N)` a la
    /// primera hoja candidata y recorriendo las hojas enlazadas (`next_leaf`) en orden.
    ///
    /// Realiza búsqueda binaria **zero-allocation** directamente sobre los bytes de
    /// cada página de 4 KiB en la caché LRU, sin reservar vectores intermedios.
    pub fn search_range(
        pager: &mut Pager,
        root_page: PageId,
        range: KeyRange,
    ) -> Result<Vec<RecordId>> {
        Self::search_range_limited(pager, root_page, range, None)
    }

    /// Variante de [`BPlusTree::search_range`] con corte temprano cuando se alcanza `limit`.
    pub fn search_range_limited(
        pager: &mut Pager,
        root_page: PageId,
        range: KeyRange,
        limit: Option<usize>,
    ) -> Result<Vec<RecordId>> {
        if range.is_empty() || limit == Some(0) {
            return Ok(Vec::new());
        }

        let start_key = match range.min {
            None => None,
            Some((lo, true)) => Some(IndexKey::min_for(lo)),
            Some((lo, false)) => match lo.checked_add(1) {
                Some(next_val) => Some(IndexKey::min_for(next_val)),
                None => return Ok(Vec::new()),
            },
        };

        let mut leaf_id = find_leaf_page(pager, root_page, start_key)?;
        let mut results = match limit {
            Some(n) => Vec::with_capacity(n.min(256)),
            None => Vec::new(),
        };
        let max_hops = pager.page_count() as usize + 1;
        let mut hops = 0usize;
        let mut is_first_leaf = true;

        while leaf_id != 0 {
            hops += 1;
            if hops > max_hops {
                return Err(DbError::CorruptData(format!(
                    "ciclo detectado en hojas del B+ Tree en la página {leaf_id}"
                )));
            }
            let buf = pager.read_page(leaf_id)?.data();
            if buf[0] != PAGE_TYPE_BTREE_LEAF {
                return Err(DbError::CorruptData(format!(
                    "se esperaba nodo hoja B+ Tree, se encontró tipo {}",
                    buf[0]
                )));
            }
            let count = usize::from(u16::from_le_bytes([buf[2], buf[3]]));
            if count > DEFAULT_MAX_LEAF_KEYS {
                return Err(DbError::CorruptData(format!(
                    "nodo hoja B+ Tree corrupto: count={count}"
                )));
            }
            let next_leaf = u32::from_le_bytes(buf[4..8].try_into().unwrap());

            // En la primera hoja usamos búsqueda binaria directa sobre los bytes sin copiar nada.
            let start_idx = if is_first_leaf {
                is_first_leaf = false;
                match start_key {
                    None => 0,
                    Some(target) => raw_leaf_lower_bound(buf, count, target),
                }
            } else {
                0
            };

            for i in start_idx..count {
                let entry = raw_leaf_entry(buf, i);
                if range.exceeds_upper(entry.key) {
                    return Ok(results);
                }
                if range.matches(entry.key) {
                    results.push(entry.record_id());
                    if limit.is_some_and(|max| results.len() >= max) {
                        return Ok(results);
                    }
                }
            }
            leaf_id = next_leaf;
        }

        Ok(results)
    }

    /// Calcula la altura actual del árbol (1 = solo hoja raíz) para diagnóstico y pruebas.
    pub fn height(pager: &mut Pager, root_page: PageId) -> Result<usize> {
        let mut height = 1;
        let mut current = root_page;
        let mut visited = HashSet::new();

        loop {
            if !visited.insert(current) {
                return Err(DbError::CorruptData(
                    "ciclo detectado calculando altura del B+ Tree".into(),
                ));
            }
            let buf = pager.read_page(current)?.data();
            match buf[0] {
                PAGE_TYPE_BTREE_LEAF => return Ok(height),
                PAGE_TYPE_BTREE_INTERNAL => {
                    current = raw_internal_child(buf, 0);
                    height += 1;
                }
                other => {
                    return Err(DbError::CorruptData(format!(
                        "tipo de página inválido dentro del B+ Tree: {other}"
                    )));
                }
            }
        }
    }

    /// Recolecta todas las páginas (`PageId`) que pertenecen a este B+ Tree (nodos internos y hojas).
    pub fn collect_pages(pager: &mut Pager, root_page: PageId) -> Result<Vec<PageId>> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        collect_pages_dfs(pager, root_page, &mut visited, &mut out, 1)?;
        Ok(out)
    }

    /// Dibuja una representación ASCII en vivo del B+ Tree almacenado en disco (Modo Rayos X).
    pub fn render_ascii(pager: &mut Pager, root_page: PageId) -> Result<String> {
        let height = Self::height(pager, root_page)?;
        let pages = Self::collect_pages(pager, root_page)?;
        let mut total_entries = 0usize;
        let mut lines = Vec::new();
        render_node_ascii(
            pager,
            root_page,
            "",
            true,
            true,
            &mut total_entries,
            &mut lines,
        )?;

        let mut header = format!(
            "B+ Tree (root=P{root_page}, altura={height}, páginas={}, entradas={total_entries})\n",
            pages.len()
        );
        for line in lines {
            header.push_str(&line);
            header.push('\n');
        }
        Ok(header.trim_end().to_string())
    }

    /// Devuelve un resumen corto de una página B+ Tree para el comando `.pages`.
    pub fn describe_page(buf: &[u8; PAGE_SIZE]) -> Result<String> {
        match buf[0] {
            PAGE_TYPE_BTREE_LEAF => {
                let leaf = LeafNode::read(buf)?;
                let range_str = match (leaf.entries.first(), leaf.entries.last()) {
                    (Some(first), Some(last)) => format!("keys=[{}..{}]", first.key, last.key),
                    _ => "vacía".into(),
                };
                Ok(format!(
                    "B+Leaf  | {:>3}/{DEFAULT_MAX_LEAF_KEYS} entradas | {range_str} | next=P{}",
                    leaf.entries.len(),
                    leaf.next_leaf
                ))
            }
            PAGE_TYPE_BTREE_INTERNAL => {
                let node = InternalNode::read(buf)?;
                Ok(format!(
                    "B+Inner | {:>3}/{DEFAULT_MAX_INTERNAL_KEYS} seps | {} hijos",
                    node.keys.len(),
                    node.children.len()
                ))
            }
            other => Err(DbError::CorruptData(format!(
                "no es una página B+ Tree: tipo {other}"
            ))),
        }
    }
}

fn collect_pages_dfs(
    pager: &mut Pager,
    page_id: PageId,
    visited: &mut HashSet<PageId>,
    out: &mut Vec<PageId>,
    depth: usize,
) -> Result<()> {
    if depth > MAX_DEPTH || !visited.insert(page_id) {
        return Err(DbError::CorruptData(format!(
            "estructura B+ Tree inválida en página {page_id}"
        )));
    }
    out.push(page_id);
    let page_type = pager.read_page(page_id)?.data()[0];
    if page_type == PAGE_TYPE_BTREE_INTERNAL {
        let node = InternalNode::read(pager.read_page(page_id)?.data())?;
        for child in node.children {
            collect_pages_dfs(pager, child, visited, out, depth + 1)?;
        }
    }
    Ok(())
}

fn format_key_preview(keys: &[i64]) -> String {
    if keys.is_empty() {
        return "[]".into();
    }
    if keys.len() <= 6 {
        let joined: Vec<String> = keys.iter().map(ToString::to_string).collect();
        format!("[{}]", joined.join(", "))
    } else {
        format!(
            "[{}, {}, {}, ..., {}, {}] ({} claves)",
            keys[0],
            keys[1],
            keys[2],
            keys[keys.len() - 2],
            keys[keys.len() - 1],
            keys.len()
        )
    }
}

fn render_node_ascii(
    pager: &mut Pager,
    page_id: PageId,
    prefix: &str,
    is_last: bool,
    is_root: bool,
    total_entries: &mut usize,
    out: &mut Vec<String>,
) -> Result<()> {
    let branch = if is_root {
        ""
    } else if is_last {
        "└── "
    } else {
        "├── "
    };

    let page_type = pager.read_page(page_id)?.data()[0];
    match page_type {
        PAGE_TYPE_BTREE_LEAF => {
            let leaf = LeafNode::read(pager.read_page(page_id)?.data())?;
            *total_entries += leaf.entries.len();
            let keys: Vec<i64> = leaf.entries.iter().map(|e| e.key).collect();
            let next_str = if leaf.next_leaf == 0 {
                "∅".into()
            } else {
                format!("P{}", leaf.next_leaf)
            };
            out.push(format!(
                "{prefix}{branch}[P{page_id} Hoja] {} -> next:{next_str}",
                format_key_preview(&keys)
            ));
        }
        PAGE_TYPE_BTREE_INTERNAL => {
            let node = InternalNode::read(pager.read_page(page_id)?.data())?;
            let seps: Vec<i64> = node.keys.iter().map(|e| e.key).collect();
            out.push(format!(
                "{prefix}{branch}[P{page_id} Interno] seps={}",
                format_key_preview(&seps)
            ));
            let child_prefix = if is_root {
                String::new()
            } else if is_last {
                format!("{prefix}    ")
            } else {
                format!("{prefix}│   ")
            };
            let last_idx = node.children.len().saturating_sub(1);
            for (idx, child) in node.children.into_iter().enumerate() {
                render_node_ascii(
                    pager,
                    child,
                    &child_prefix,
                    idx == last_idx,
                    false,
                    total_entries,
                    out,
                )?;
            }
        }
        other => {
            return Err(DbError::CorruptData(format!(
                "tipo de página inválido {other} renderizando B+ Tree"
            )));
        }
    }
    Ok(())
}

#[inline]
fn raw_leaf_entry(buf: &[u8; PAGE_SIZE], idx: usize) -> IndexKey {
    let offset = BTREE_HEADER_SIZE + idx * INDEX_KEY_SIZE;
    IndexKey::read_from(&buf[offset..offset + INDEX_KEY_SIZE])
}

#[inline]
fn raw_leaf_lower_bound(buf: &[u8; PAGE_SIZE], count: usize, target: IndexKey) -> usize {
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if raw_leaf_entry(buf, mid) < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

const INTERNAL_SLOT_STRIDE: usize = INDEX_KEY_SIZE + CHILD_PTR_SIZE;

#[inline]
fn raw_internal_child(buf: &[u8; PAGE_SIZE], idx: usize) -> PageId {
    let offset = BTREE_HEADER_SIZE + idx * INTERNAL_SLOT_STRIDE;
    u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap())
}

#[inline]
fn raw_internal_key(buf: &[u8; PAGE_SIZE], idx: usize) -> IndexKey {
    let offset = BTREE_HEADER_SIZE + CHILD_PTR_SIZE + idx * INTERNAL_SLOT_STRIDE;
    IndexKey::read_from(&buf[offset..offset + INDEX_KEY_SIZE])
}

#[inline]
fn raw_internal_child_index(buf: &[u8; PAGE_SIZE], key_count: usize, target: IndexKey) -> usize {
    let mut lo = 0usize;
    let mut hi = key_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if raw_internal_key(buf, mid) <= target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn find_leaf_page(
    pager: &mut Pager,
    root_page: PageId,
    target: Option<IndexKey>,
) -> Result<PageId> {
    let mut current = root_page;
    let mut depth = 0usize;

    loop {
        depth += 1;
        if depth > MAX_DEPTH {
            return Err(DbError::CorruptData(format!(
                "ciclo detectado descendiendo por el B+ Tree en la página {current}"
            )));
        }

        let buf = pager.read_page(current)?.data();
        match buf[0] {
            PAGE_TYPE_BTREE_LEAF => return Ok(current),
            PAGE_TYPE_BTREE_INTERNAL => {
                let key_count = usize::from(u16::from_le_bytes([buf[2], buf[3]]));
                if key_count > DEFAULT_MAX_INTERNAL_KEYS {
                    return Err(DbError::CorruptData(format!(
                        "nodo interno B+ Tree corrupto: key_count={key_count}"
                    )));
                }
                let child_idx = match target {
                    None => 0,
                    Some(key) => raw_internal_child_index(buf, key_count, key),
                };
                current = raw_internal_child(buf, child_idx);
            }
            other => {
                return Err(DbError::CorruptData(format!(
                    "página de tipo desconocido {other} dentro del B+ Tree"
                )));
            }
        }
    }
}

fn insert_recursive(
    pager: &mut Pager,
    page_id: PageId,
    entry: IndexKey,
    max_leaf_keys: usize,
    max_internal_keys: usize,
    depth: usize,
) -> Result<Option<(IndexKey, PageId)>> {
    if depth > MAX_DEPTH {
        return Err(DbError::CorruptData(
            "profundidad de B+ Tree inválida".into(),
        ));
    }
    let buf = pager.read_page(page_id)?.data();
    let count = usize::from(u16::from_le_bytes([buf[2], buf[3]]));

    match buf[0] {
        PAGE_TYPE_BTREE_LEAF => {
            if count > DEFAULT_MAX_LEAF_KEYS {
                return Err(DbError::CorruptData(
                    "demasiadas claves en hoja B+ Tree".into(),
                ));
            }
            let pos = raw_leaf_lower_bound(buf, count, entry);
            if pos < count && raw_leaf_entry(buf, pos) == entry {
                return Ok(None);
            }
            // Sin división solo hay que desplazar la cola de la hoja.
            if count < max_leaf_keys {
                let start = BTREE_HEADER_SIZE + pos * INDEX_KEY_SIZE;
                let end = BTREE_HEADER_SIZE + count * INDEX_KEY_SIZE;
                let buf = pager.read_page_mut(page_id)?.data_mut();
                buf.copy_within(start..end, start + INDEX_KEY_SIZE);
                entry.write_to(&mut buf[start..start + INDEX_KEY_SIZE]);
                buf[2..4].copy_from_slice(&((count + 1) as u16).to_le_bytes());
                return Ok(None);
            }
            let mut leaf = LeafNode::read(buf)?;
            leaf.entries.insert(pos, entry);

            // División de hoja: el separador se COPIA hacia arriba (permanece en la hoja derecha).
            let mid = leaf.entries.len() / 2;
            let right_entries = leaf.entries.split_off(mid);
            let promoted = right_entries[0];

            let right_id = pager.allocate_page()?;
            let old_next = leaf.next_leaf;
            leaf.next_leaf = right_id;

            let right_leaf = LeafNode {
                next_leaf: old_next,
                prev_leaf: page_id,
                entries: right_entries,
            };

            leaf.write(pager.read_page_mut(page_id)?.data_mut());
            right_leaf.write(pager.read_page_mut(right_id)?.data_mut());

            if old_next != 0 {
                let mut next_node = LeafNode::read(pager.read_page(old_next)?.data())?;
                next_node.prev_leaf = right_id;
                next_node.write(pager.read_page_mut(old_next)?.data_mut());
            }

            Ok(Some((promoted, right_id)))
        }
        PAGE_TYPE_BTREE_INTERNAL => {
            if count > DEFAULT_MAX_INTERNAL_KEYS {
                return Err(DbError::CorruptData(
                    "demasiadas claves en nodo interno B+ Tree".into(),
                ));
            }
            let child_idx = raw_internal_child_index(buf, count, entry);
            let child_page = raw_internal_child(buf, child_idx);
            let Some((sep, right_child)) = insert_recursive(
                pager,
                child_page,
                entry,
                max_leaf_keys,
                max_internal_keys,
                depth + 1,
            )?
            else {
                return Ok(None);
            };

            let mut node = InternalNode::read(pager.read_page(page_id)?.data())?;
            node.keys.insert(child_idx, sep);
            node.children.insert(child_idx + 1, right_child);

            if node.keys.len() <= max_internal_keys {
                node.write(pager.read_page_mut(page_id)?.data_mut());
                return Ok(None);
            }

            // División de nodo interno: la clave media se EMPUJA hacia el padre (no se duplica).
            let mid = node.keys.len() / 2;
            let right_keys = node.keys.split_off(mid + 1);
            let promoted = node.keys.pop().expect("clave media existe");
            let right_children = node.children.split_off(mid + 1);

            let right_id = pager.allocate_page()?;
            let right_node = InternalNode {
                keys: right_keys,
                children: right_children,
            };

            node.write(pager.read_page_mut(page_id)?.data_mut());
            right_node.write(pager.read_page_mut(right_id)?.data_mut());

            Ok(Some((promoted, right_id)))
        }
        other => Err(DbError::CorruptData(format!(
            "tipo de página inesperado {other} en B+ Tree"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_db_path(label: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "minidb_btree_{label}_{}_{id}.db",
            std::process::id()
        ))
    }

    #[test]
    fn deep_splits_duplicates_ranges_and_deletes_match_reference() {
        let mut pager = Pager::in_memory_with_capacity(8);
        let mut root = BPlusTree::create(&mut pager).unwrap();

        // Usamos orden pequeño (4) para forzar múltiples divisiones de hojas, internos y raíz.
        let mut reference: Vec<(i64, RecordId)> = Vec::new();
        for i in 0..400i64 {
            // Orden pseudoaleatorio determinístico con claves repetidas (key = (i * 73) % 120)
            let key = ((i * 73) % 120) - 40;
            let rid = RecordId {
                page_id: (i as u32 / 10) + 1,
                slot_id: (i % 10) as u16,
            };
            root = BPlusTree::insert_with_limits(&mut pager, root, IndexKey::new(key, rid), 4, 4)
                .unwrap();
            reference.push((key, rid));
        }

        let height = BPlusTree::height(&mut pager, root).unwrap();
        assert!(
            height >= 4,
            "con orden 4 y 400 entradas el árbol debería tener altura >= 4 (actual: {height})"
        );

        // Probar igualdad exacta para todas las claves posibles (incluyendo duplicados y ausentes)
        for k in -45..85i64 {
            let mut expected: Vec<RecordId> = reference
                .iter()
                .filter(|&&(rk, _)| rk == k)
                .map(|&(_, rid)| rid)
                .collect();
            expected.sort_by_key(|r| (r.page_id, r.slot_id));

            let actual = BPlusTree::search_eq(&mut pager, root, k).unwrap();
            assert_eq!(actual, expected, "falló search_eq para clave {k}");
        }

        // Probar rangos abiertos y cerrados: (10, 35], [-10, 10), > 50, <= -20
        let ranges = [
            KeyRange {
                min: Some((10, false)),
                max: Some((35, true)),
            },
            KeyRange {
                min: Some((-10, true)),
                max: Some((10, false)),
            },
            KeyRange {
                min: Some((50, false)),
                max: None,
            },
            KeyRange {
                min: None,
                max: Some((-20, true)),
            },
        ];

        for range in ranges {
            let mut expected: Vec<(i64, RecordId)> = reference
                .iter()
                .copied()
                .filter(|&(k, _)| range.matches(k))
                .collect();
            expected.sort_by_key(|&(k, r)| (k, r.page_id, r.slot_id));
            let expected_rids: Vec<RecordId> = expected.into_iter().map(|(_, r)| r).collect();

            let actual = BPlusTree::search_range(&mut pager, root, range).unwrap();
            assert_eq!(actual, expected_rids, "falló search_range para {range:?}");
        }

        // Eliminar la mitad de las entradas y verificar de nuevo
        for &(k, rid) in reference.iter().step_by(2) {
            assert!(BPlusTree::delete(&mut pager, root, k, rid).unwrap());
            assert!(!BPlusTree::delete(&mut pager, root, k, rid).unwrap());
        }

        let remaining: Vec<(i64, RecordId)> = reference.into_iter().skip(1).step_by(2).collect();
        let all_actual = BPlusTree::search_range(
            &mut pager,
            root,
            KeyRange {
                min: None,
                max: None,
            },
        )
        .unwrap();
        assert_eq!(all_actual.len(), remaining.len());
    }

    #[test]
    fn btree_persists_across_pager_reopen() {
        let path = temp_db_path("persist");
        let _ = fs::remove_file(&path);

        let root = {
            let mut pager = Pager::open(&path).unwrap();
            let mut root = BPlusTree::create(&mut pager).unwrap();
            for i in 1..=600i64 {
                let rid = RecordId {
                    page_id: (i as u32) + 100,
                    slot_id: (i % 50) as u16,
                };
                root = BPlusTree::insert(&mut pager, root, i, rid).unwrap();
            }
            assert!(BPlusTree::height(&mut pager, root).unwrap() >= 2);
            pager.flush_all().unwrap();
            root
        };

        {
            let mut pager = Pager::open(&path).unwrap();
            let found = BPlusTree::search_range(
                &mut pager,
                root,
                KeyRange {
                    min: Some((250, true)),
                    max: Some((255, true)),
                },
            )
            .unwrap();
            assert_eq!(found.len(), 6);
            assert_eq!(
                found[0],
                RecordId {
                    page_id: 350,
                    slot_id: 0
                }
            );
            assert_eq!(
                found[5],
                RecordId {
                    page_id: 355,
                    slot_id: 5
                }
            );
        }

        let _ = fs::remove_file(&path);
    }
}
