//! Apertura de archivos locales en directorios controlados por el usuario.
use std::fs::{self, File, OpenOptions};
use std::io;
use std::ops::{Deref, DerefMut};
use std::path::Path;

use crate::error::{DbError, Result};

pub(crate) fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

#[derive(Debug)]
pub(crate) struct LockedFile(File);

impl Deref for LockedFile {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

impl DerefMut for LockedFile {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        // Un proceso recién creado puede conservar el descriptor hasta exec().
        // Liberar aquí evita que ese intervalo retrase la reapertura de la base.
        let _ = self.0.unlock();
    }
}

/// Mantener este descriptor abierto conserva el bloqueo durante la recuperación y el uso.
pub(crate) fn open_locked(path: &Path) -> Result<LockedFile> {
    let file = match private_options().read(true).create_new(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.is_file() {
                return Err(DbError::ExecutionError(format!(
                    "se requiere un archivo regular sin enlaces simbólicos: {}",
                    path.display()
                )));
            }
            let file = private_options().read(true).open(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let opened = file.metadata()?;
                if opened.nlink() != 1
                    || opened.dev() != metadata.dev()
                    || opened.ino() != metadata.ino()
                {
                    return Err(DbError::ExecutionError(format!(
                        "archivo con enlaces múltiples o sustituido durante la apertura: {}",
                        path.display()
                    )));
                }
            }
            file
        }
        Err(err) => return Err(err.into()),
    };
    file.try_lock().map_err(|err| match err {
        fs::TryLockError::WouldBlock => {
            DbError::ExecutionError(format!("el archivo '{}' ya está en uso", path.display()))
        }
        fs::TryLockError::Error(err) => DbError::Io(err),
    })?;
    Ok(LockedFile(file))
}
