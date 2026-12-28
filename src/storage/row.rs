use crate::error::{DbError, Result};

/// Registro clave-valor serializable en formato binario para la Fase 2.
///
/// Formato binario explícito en Little-Endian con prefijos de longitud:
/// ```text
/// [key_len: u32 LE][key bytes UTF-8][val_len: u32 LE][val bytes UTF-8]
/// ```
///
/// Usar prefijos de longitud en lugar de delimitadores (`\0`, `\n`, `,`)
/// permite guardar cualquier texto arbitrario (incluyendo espacios, comas,
/// saltos de línea o Unicode) sin necesidad de escapar caracteres.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_ascii_and_unicode_records() {
        let original = KvRecord::new("usuario".into(), "Andrés Pérez 🚀".into());
        let encoded = original.encode();
        // 4 + 7 ("usuario") + 4 + 19 ("Andrés Pérez 🚀" en UTF-8)
        assert_eq!(encoded.len(), 8 + original.key.len() + original.value.len());
        let decoded = KvRecord::decode(&encoded).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn rejects_truncated_trailing_and_invalid_utf8() {
        let mut encoded = KvRecord::new("a".into(), "hola".into()).encode();
        // Truncado
        assert!(matches!(
            KvRecord::decode(&encoded[..encoded.len() - 1]),
            Err(DbError::CorruptData(_))
        ));
        // Bytes sobrantes
        encoded.push(0xFF);
        assert!(matches!(
            KvRecord::decode(&encoded),
            Err(DbError::CorruptData(_))
        ));
        // UTF-8 inválido en el valor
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
