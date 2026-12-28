use std::fmt;
use std::hash::{Hash, Hasher};

use crate::error::{DbError, Result};
use crate::parser::DataType;

/// Valor tipado de una celda SQL en `miniDB`.
#[derive(Debug, Clone)]
pub enum Value {
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
    Null,
}

fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => canonical_f64_bits(*a) == canonical_f64_bits(*b),
            (Value::Text(a), Value::Text(b)) => a == b,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Null, Value::Null) => true,
            _ => false,
        }
    }
}

impl Eq for Value {}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Value::Int(n) => n.hash(state),
            Value::Float(f) => canonical_f64_bits(*f).hash(state),
            Value::Text(s) => s.hash(state),
            Value::Bool(b) => b.hash(state),
            Value::Null => {}
        }
    }
}

impl Value {
    /// Verifica si el valor es compatible con el tipo declarado de una columna.
    pub fn matches_type(&self, data_type: DataType) -> bool {
        matches!(
            (self, data_type),
            (Value::Null, _)
                | (Value::Int(_), DataType::Int)
                | (Value::Text(_), DataType::Text)
                | (Value::Bool(_), DataType::Bool)
        )
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Int(_) => "INT",
            Value::Float(_) => "FLOAT",
            Value::Text(_) => "TEXT",
            Value::Bool(_) => "BOOL",
            Value::Null => "NULL",
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Int(n) => write!(f, "{n}"),
            Value::Float(v) => {
                // Evita ruido de punto flotante tipo `23.500000000000004` manteniendo precisión limpia.
                let rounded = (v * 1_000_000.0).round() / 1_000_000.0;
                write!(f, "{rounded}")
            }
            Value::Text(s) => write!(f, "{s}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Null => write!(f, "NULL"),
        }
    }
}

/// Fila relacional compuesta por valores tipados serializable en binario.
///
/// Formato binario Little-Endian autodescriptivo:
/// ```text
/// [col_count: u16 LE]
/// por cada columna:
///   tag 0u8                     -> Null
///   tag 1u8 + [i64 LE (8 B)]    -> Int
///   tag 2u8 + [u32 LE][UTF-8]   -> Text
///   tag 3u8 + [0u8 | 1u8]       -> Bool
///   tag 4u8 + [f64 LE (8 B)]    -> Float
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub values: Vec<Value>,
}

const TAG_NULL: u8 = 0;
const TAG_INT: u8 = 1;
const TAG_TEXT: u8 = 2;
const TAG_BOOL: u8 = 3;
const TAG_FLOAT: u8 = 4;

impl Row {
    pub fn new(values: Vec<Value>) -> Self {
        Self { values }
    }

    /// Serializa la fila completa a bytes determinísticos en Little-Endian.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let col_count = u16::try_from(self.values.len()).expect("demasiadas columnas en una fila");
        out.extend_from_slice(&col_count.to_le_bytes());

        for value in &self.values {
            match value {
                Value::Null => out.push(TAG_NULL),
                Value::Int(n) => {
                    out.push(TAG_INT);
                    out.extend_from_slice(&n.to_le_bytes());
                }
                Value::Text(s) => {
                    out.push(TAG_TEXT);
                    write_string(&mut out, s);
                }
                Value::Bool(b) => {
                    out.push(TAG_BOOL);
                    out.push(u8::from(*b));
                }
                Value::Float(v) => {
                    out.push(TAG_FLOAT);
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        out
    }

    /// Deserializa una fila validando etiquetas, longitudes, UTF-8 y ausencia de bytes sobrantes.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut cursor = 0;
        let col_count = usize::from(read_u16_le(bytes, &mut cursor)?);
        if col_count > bytes.len() - cursor {
            return Err(DbError::CorruptData(
                "cantidad de columnas inválida en fila".into(),
            ));
        }
        let mut values = Vec::with_capacity(col_count);

        for _ in 0..col_count {
            let tag = read_u8(bytes, &mut cursor)?;
            let value = match tag {
                TAG_NULL => Value::Null,
                TAG_INT => Value::Int(read_i64_le(bytes, &mut cursor)?),
                TAG_TEXT => Value::Text(read_string(bytes, &mut cursor)?),
                TAG_BOOL => {
                    let raw = read_u8(bytes, &mut cursor)?;
                    match raw {
                        0 => Value::Bool(false),
                        1 => Value::Bool(true),
                        other => {
                            return Err(DbError::CorruptData(format!(
                                "valor booleano inválido en fila: {other}"
                            )));
                        }
                    }
                }
                TAG_FLOAT => {
                    let bits = read_i64_le(bytes, &mut cursor)? as u64;
                    Value::Float(f64::from_bits(bits))
                }
                other => {
                    return Err(DbError::CorruptData(format!(
                        "etiqueta de tipo desconocida en fila: {other}"
                    )));
                }
            };
            values.push(value);
        }

        if cursor != bytes.len() {
            return Err(DbError::CorruptData(format!(
                "bytes sobrantes al decodificar Row: leídos {cursor} de {}",
                bytes.len()
            )));
        }

        Ok(Self { values })
    }
}

/// Registro clave-valor serializable en formato binario para la Fase 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvRecord {
    pub key: String,
    pub value: String,
}

impl KvRecord {
    pub fn new(key: String, value: String) -> Self {
        Self { key, value }
    }

    /// Serializa el registro a una secuencia determinística de bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.key.len() + self.value.len());
        write_string(&mut out, &self.key);
        write_string(&mut out, &self.value);
        out
    }

    /// Deserializa un registro desde bytes y valida que no falten ni sobren bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut cursor = 0;
        let key = read_string(bytes, &mut cursor)?;
        let value = read_string(bytes, &mut cursor)?;

        if cursor != bytes.len() {
            return Err(DbError::CorruptData(format!(
                "bytes sobrantes al decodificar KvRecord: leídos {cursor} de {}",
                bytes.len()
            )));
        }

        Ok(Self { key, value })
    }
}

/// Escribe una cadena UTF-8 precedida por su longitud en bytes (`u32` Little-Endian).
pub fn write_string(out: &mut Vec<u8>, s: &str) {
    let len = u32::try_from(s.len()).expect("cadena excede u32::MAX bytes");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

/// Lee un byte (`u8`) avanzando `cursor`.
pub fn read_u8(bytes: &[u8], cursor: &mut usize) -> Result<u8> {
    if *cursor >= bytes.len() {
        return Err(DbError::CorruptData("registro truncado al leer u8".into()));
    }
    let val = bytes[*cursor];
    *cursor += 1;
    Ok(val)
}

/// Lee un entero `u16` Little-Endian avanzando `cursor`.
pub fn read_u16_le(bytes: &[u8], cursor: &mut usize) -> Result<u16> {
    let end = cursor
        .checked_add(2)
        .ok_or_else(|| DbError::CorruptData("desbordamiento de cursor leyendo u16".into()))?;
    if end > bytes.len() {
        return Err(DbError::CorruptData("registro truncado al leer u16".into()));
    }
    let arr: [u8; 2] = bytes[*cursor..end].try_into().unwrap();
    *cursor = end;
    Ok(u16::from_le_bytes(arr))
}

/// Lee una cadena UTF-8 con prefijo de longitud `u32` Little-Endian avanzando `cursor`.
pub fn read_string(bytes: &[u8], cursor: &mut usize) -> Result<String> {
    let len = read_u32_le(bytes, cursor)? as usize;
    let end = cursor.checked_add(len).ok_or_else(|| {
        DbError::CorruptData("desbordamiento de longitud al leer cadena binaria".into())
    })?;

    if end > bytes.len() {
        return Err(DbError::CorruptData(format!(
            "registro truncado: se esperaban {len} bytes de texto, quedan {}",
            bytes.len().saturating_sub(*cursor)
        )));
    }

    let slice = &bytes[*cursor..end];
    *cursor = end;
    let text = std::str::from_utf8(slice)
        .map_err(|err| DbError::CorruptData(format!("texto UTF-8 inválido en registro: {err}")))?;
    Ok(text.to_string())
}

/// Lee un entero `u32` Little-Endian avanzando `cursor`.
pub fn read_u32_le(bytes: &[u8], cursor: &mut usize) -> Result<u32> {
    let end = cursor
        .checked_add(4)
        .ok_or_else(|| DbError::CorruptData("desbordamiento de cursor leyendo u32".into()))?;
    if end > bytes.len() {
        return Err(DbError::CorruptData(
            "registro truncado al leer prefijo de longitud u32".into(),
        ));
    }
    let arr: [u8; 4] = bytes[*cursor..end].try_into().unwrap();
    *cursor = end;
    Ok(u32::from_le_bytes(arr))
}

/// Lee un entero con signo `i64` Little-Endian avanzando `cursor`.
pub fn read_i64_le(bytes: &[u8], cursor: &mut usize) -> Result<i64> {
    let end = cursor
        .checked_add(8)
        .ok_or_else(|| DbError::CorruptData("desbordamiento de cursor leyendo i64".into()))?;
    if end > bytes.len() {
        return Err(DbError::CorruptData("registro truncado al leer i64".into()));
    }
    let arr: [u8; 8] = bytes[*cursor..end].try_into().unwrap();
    *cursor = end;
    Ok(i64::from_le_bytes(arr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_ascii_and_unicode_records() {
        let original = KvRecord::new("usuario".into(), "Andrés Pérez 🚀".into());
        let encoded = original.encode();
        assert_eq!(encoded.len(), 8 + original.key.len() + original.value.len());
        let decoded = KvRecord::decode(&encoded).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn roundtrip_typed_sql_row() {
        let row = Row::new(vec![
            Value::Int(-42),
            Value::Text("Laura Gómez".into()),
            Value::Bool(true),
            Value::Null,
        ]);
        let encoded = row.encode();
        let decoded = Row::decode(&encoded).unwrap();
        assert_eq!(decoded, row);
    }

    #[test]
    fn rejects_corrupt_row_encodings() {
        let mut encoded = Row::new(vec![Value::Int(1), Value::Text("ok".into())]).encode();
        assert!(matches!(
            Row::decode(&encoded[..encoded.len() - 1]),
            Err(DbError::CorruptData(_))
        ));
        encoded.push(0x00);
        assert!(matches!(
            Row::decode(&encoded),
            Err(DbError::CorruptData(_))
        ));
        let bad_tag = vec![1, 0, 99];
        assert!(matches!(
            Row::decode(&bad_tag),
            Err(DbError::CorruptData(_))
        ));
    }

    #[test]
    fn rejects_truncated_trailing_and_invalid_utf8() {
        let mut encoded = KvRecord::new("a".into(), "hola".into()).encode();
        assert!(matches!(
            KvRecord::decode(&encoded[..encoded.len() - 1]),
            Err(DbError::CorruptData(_))
        ));
        encoded.push(0xFF);
        assert!(matches!(
            KvRecord::decode(&encoded),
            Err(DbError::CorruptData(_))
        ));
        let bad_utf8 = vec![
            1, 0, 0, 0, b'k', // key = "k"
            2, 0, 0, 0, 0xFF, 0xFE, // value = UTF-8 inválido
        ];
        assert!(matches!(
            KvRecord::decode(&bad_utf8),
            Err(DbError::CorruptData(_))
        ));
    }
}
