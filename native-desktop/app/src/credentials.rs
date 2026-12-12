use gpui_kit::Result;
use std::{io, ptr, slice};
use tabby_terminal_core::ssh::SavedPassword;
use windows_sys::Win32::{
    Foundation::ERROR_NOT_FOUND,
    Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
        CredDeleteW, CredFree, CredReadW, CredWriteW,
    },
};
use zeroize::{Zeroize, Zeroizing};

pub struct WindowsPassword {
    target: Vec<u16>,
}

impl WindowsPassword {
    pub fn new(profile: &str, host: &str, port: u16, user: &str, pin: Option<&str>) -> Self {
        Self::scoped(
            "SSH",
            &[
                profile,
                host,
                user,
                pin.unwrap_or_default(),
                &port.to_string(),
            ],
        )
    }

    pub fn for_key(profile: &str, path: &std::path::Path) -> Self {
        Self::scoped("SSH-key", &[profile, &path.to_string_lossy()])
    }

    fn scoped(scope: &str, parts: &[&str]) -> Self {
        // Generic Windows credential names compare case-insensitively. Hex preserves
        // case-sensitive SSH usernames and avoids delimiter collisions.
        let mut target = format!("Tabby.Native/{scope}/");
        for part in parts {
            use std::fmt::Write;
            for byte in part.bytes() {
                let _ = write!(target, "{byte:02x}");
            }
            target.push('/');
        }
        Self {
            target: target.encode_utf16().chain([0]).collect(),
        }
    }

    pub fn forget(&self) -> Result<()> {
        // SAFETY: target is a live NUL-terminated UTF-16 string.
        let deleted = unsafe { CredDeleteW(self.target.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if deleted == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                return Err(error.into());
            }
        }
        Ok(())
    }
}

impl SavedPassword for WindowsPassword {
    fn load(&self) -> Result<Option<Zeroizing<String>>> {
        let mut credential = ptr::null_mut();
        // SAFETY: target and the writable out pointer live through the call.
        if unsafe { CredReadW(self.target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
                Ok(None)
            } else {
                Err(error.into())
            };
        }
        // SAFETY: a successful CredRead returns a credential and its blob in one allocation.
        let result = unsafe {
            let entry = &*credential;
            let result = if entry.CredentialBlobSize == 0 {
                Ok(Zeroizing::new(String::new()))
            } else {
                let bytes = slice::from_raw_parts_mut(
                    entry.CredentialBlob,
                    entry.CredentialBlobSize as usize,
                );
                let result =
                    std::str::from_utf8(bytes).map(|value| Zeroizing::new(value.to_owned()));
                bytes.zeroize();
                result
            };
            CredFree(credential.cast());
            result
        };
        Ok(Some(result?))
    }

    fn save(&self, password: &str) -> Result<()> {
        if password.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
            return Err(
                io::Error::other("SSH password exceeds the Windows credential size limit").into(),
            );
        }
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: self.target.as_ptr().cast_mut(),
            CredentialBlobSize: password.len() as u32,
            CredentialBlob: password.as_ptr().cast_mut(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // SAFETY: CredWrite reads the descriptor and buffers before it returns.
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "writes and removes a dedicated Windows Credential Manager fixture"]
    fn windows_credentials_round_trip() -> Result<()> {
        let unique = format!(
            "test-fixture-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
        );
        let store = WindowsPassword::new(&unique, "loopback.invalid", 22, "test", None);
        assert!(store.load()?.is_none());
        struct Cleanup<'a>(&'a WindowsPassword);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                let _ = self.0.forget();
            }
        }
        let cleanup = Cleanup(&store);
        let result = (|| -> Result<()> {
            store.save("fixture-value")?;
            assert!(
                store
                    .load()?
                    .is_some_and(|value| value.as_str() == "fixture-value")
            );
            Ok(())
        })();
        store.forget()?;
        drop(cleanup);
        result?;
        assert!(store.load()?.is_none());
        Ok(())
    }
}
