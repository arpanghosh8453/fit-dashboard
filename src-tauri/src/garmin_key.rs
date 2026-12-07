use std::{
    fs,
    io::{self, Write},
    path::Path,
};

use anyhow::{anyhow, Context, Result};
use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN},
    rand::{SecureRandom, SystemRandom},
};
use tempfile::NamedTempFile;

const CREDENTIAL_FILE: &str = ".garmin-api-key.enc";
const ENCRYPTION_KEY_FILE: &str = ".garmin-encryption-key";
const CONTEXT: &[u8] = b"FIT Dashboard Garmin API key v1";

pub fn exists(directory: &Path) -> Result<bool> {
    directory
        .join(CREDENTIAL_FILE)
        .try_exists()
        .context("Could not check for the saved Garmin API key")
}

pub fn save(directory: &Path, api_key: &str) -> Result<()> {
    let rng = SystemRandom::new();
    let key_path = directory.join(ENCRYPTION_KEY_FILE);
    if !key_path.try_exists()? {
        let mut key = [0; 32];
        fill_random(&rng, &mut key)?;
        match write_temp(directory, &key)?.persist_noclobber(&key_path) {
            Ok(_) => (),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(err) => return Err(err.into()),
        }
    }

    let key = read_encryption_key(directory)?;
    let mut nonce = [0; NONCE_LEN];
    fill_random(&rng, &mut nonce)?;
    let mut encrypted = api_key.as_bytes().to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(CONTEXT),
        &mut encrypted,
    )
    .map_err(|_| anyhow!("Could not encrypt the Garmin API key"))?;
    let mut contents = nonce.to_vec();
    contents.extend(encrypted);
    write_temp(directory, &contents)?.persist(directory.join(CREDENTIAL_FILE))?;
    Ok(())
}

pub fn load(directory: &Path) -> Result<String> {
    let mut contents = match fs::read(directory.join(CREDENTIAL_FILE)) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(anyhow!("Save a Garmin API key first"));
        }
        Err(err) => return Err(err).context("Could not read the saved Garmin API key"),
    };
    let (nonce, ciphertext) = contents
        .split_at_mut_checked(NONCE_LEN)
        .context("The saved Garmin API key is damaged. Save the key again")?;
    let nonce = Nonce::try_assume_unique_for_key(nonce)
        .map_err(|_| anyhow!("The saved Garmin API key is damaged. Save the key again"))?;
    let plaintext = read_encryption_key(directory)?
        .open_in_place(nonce, Aad::from(CONTEXT), ciphertext)
        .map_err(|_| anyhow!("Could not decrypt the saved Garmin API key. Save the key again"))?;
    Ok(std::str::from_utf8(plaintext)
        .context("The saved Garmin API key is damaged. Save the key again")?
        .to_owned())
}

pub fn remove(directory: &Path) -> Result<()> {
    match fs::remove_file(directory.join(CREDENTIAL_FILE)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).context("Could not remove the saved Garmin API key"),
    }
}

fn read_encryption_key(directory: &Path) -> Result<LessSafeKey> {
    let bytes = fs::read(directory.join(ENCRYPTION_KEY_FILE))
        .context("Could not read the local Garmin encryption key")?;
    let key = UnboundKey::new(&AES_256_GCM, &bytes)
        .map_err(|_| anyhow!("The local Garmin encryption key is damaged"))?;
    Ok(LessSafeKey::new(key))
}

fn write_temp(directory: &Path, contents: &[u8]) -> io::Result<NamedTempFile> {
    // NamedTempFile creates files with mode 0600 on Unix.
    let mut file = NamedTempFile::new_in(directory)?;
    file.write_all(contents)?;
    file.as_file().sync_all()?;
    Ok(file)
}

fn fill_random(rng: &SystemRandom, bytes: &mut [u8]) -> Result<()> {
    rng.fill(bytes)
        .map_err(|_| anyhow!("Could not generate secure random data"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_key_is_encrypted_and_can_be_replaced_or_removed() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let directory = directory.path();
        let api_key = "example-garmin-api-key";
        save(directory, api_key)?;
        assert_eq!(load(directory)?, api_key);
        let mut stored = fs::read(directory.join(CREDENTIAL_FILE))?;
        assert!(!stored
            .windows(api_key.len())
            .any(|bytes| bytes == api_key.as_bytes()));
        let last = stored.last_mut().unwrap();
        *last ^= 1;
        fs::write(directory.join(CREDENTIAL_FILE), stored)?;
        assert!(load(directory).is_err());
        save(directory, "replacement-key")?;
        assert_eq!(load(directory)?, "replacement-key");
        remove(directory)?;
        assert!(!exists(directory)?);
        Ok(())
    }
}
