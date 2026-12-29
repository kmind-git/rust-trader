//! FIX acceptor sequence numbers survive process exit independently of FIX logging.
//! The file lock also prevents two connections from using the same session.
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

pub(super) struct SequenceStore(Mutex<File>);

#[derive(Default)]
pub(super) struct Cursors {
    pub sent: u64,
    pub received: u64,
}

// Store a complement with each counter so partial writes fail closed.
fn record(n: u64) -> [u8; 16] {
    ((u128::from(n) << 64) | u128::from(!n)).to_le_bytes()
}

fn read_counter(file: &mut File) -> io::Result<u64> {
    let mut bytes = [0; 16];
    file.read_exact(&mut bytes)?;
    let n = (u128::from_le_bytes(bytes) >> 64) as u64;
    if record(n) != bytes {
        return Err(io::Error::other("corrupt FIX sequence counter"));
    }
    Ok(n)
}

impl SequenceStore {
    pub fn open(
        dir: &Path,
        version: &str,
        sender: &str,
        client: &str,
        resume: bool,
    ) -> io::Result<Option<(Self, Cursors)>> {
        // CompIDs can include path separators. Encode each independently.
        let hex = |id: &str| id.bytes().map(|b| format!("{b:02x}")).collect::<String>();
        let dir = dir.join(hex(version)).join(hex(sender));
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.seq", hex(client)));
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => (),
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(e),
        }
        let size = file.metadata()?.len();
        let cursors = if resume && size != 0 {
            if size != 32 {
                return Err(io::Error::other("invalid FIX sequence file size"));
            }
            Cursors {
                sent: read_counter(&mut file)?,
                received: read_counter(&mut file)?,
            }
        } else {
            file.write_all(&record(0).repeat(2))?;
            file.set_len(32)?;
            Cursors::default()
        };
        Ok(Some((Self(Mutex::new(file)), cursors)))
    }

    // Unbuffered writes reach the OS before processing/sending a frame.
    // This covers process restarts, not power loss or historical replay.
    fn save(&self, offset: u64, seq: u64) -> io::Result<()> {
        let mut file = self.0.lock().unwrap();
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&record(seq))
    }

    pub fn sent(&self, seq: u64) -> io::Result<()> {
        self.save(0, seq)
    }
    pub fn received(&self, seq: u64) -> io::Result<()> {
        self.save(16, seq)
    }
}
