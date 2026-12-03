//! The sparse file that holds a drive's data.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

pub struct Backing {
    file: File,
    path: PathBuf,
    size: u64,
}

impl Backing {
    /// Create a new sparse backing file. Fails if the file already exists so
    /// we never clobber someone's data.
    pub fn create(path: &Path, size: u64) -> io::Result<Backing> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        file.set_len(size)?;
        Ok(Backing {
            file,
            path: path.to_path_buf(),
            size,
        })
    }

    /// Open an existing backing file, checking it is the size we expect.
    pub fn open(path: &Path, size: u64) -> io::Result<Backing> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let actual = file.metadata()?.len();
        if actual != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is {actual} bytes, drive state says {size}",
                    path.display()
                ),
            ));
        }
        Ok(Backing {
            file,
            path: path.to_path_buf(),
            size,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.check_range(offset, buf.len())?;
        self.file.read_exact_at(buf, offset)
    }

    pub fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.check_range(offset, buf.len())?;
        self.file.write_all_at(buf, offset)
    }

    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// Deallocate a range so it reads back as zeroes and stops using space.
    #[cfg(target_os = "linux")]
    pub fn punch_hole(&self, offset: u64, len: u64) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        self.check_range(offset, len as usize)?;
        let rc = unsafe {
            libc::fallocate(
                self.file.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                offset as libc::off_t,
                len as libc::off_t,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Non-Linux fallback: write zeroes. Correct, but doesn't free space.
    #[cfg(not(target_os = "linux"))]
    pub fn punch_hole(&self, offset: u64, len: u64) -> io::Result<()> {
        self.check_range(offset, len as usize)?;
        let zeroes = vec![0u8; 1 << 20];
        let mut done = 0u64;
        while done < len {
            let n = (len - done).min(zeroes.len() as u64) as usize;
            self.file.write_all_at(&zeroes[..n], offset + done)?;
            done += n as u64;
        }
        Ok(())
    }

    /// Bytes actually allocated on the host filesystem.
    pub fn allocated_bytes(&self) -> io::Result<u64> {
        use std::os::unix::fs::MetadataExt;
        Ok(self.file.metadata()?.blocks() * 512)
    }

    fn check_range(&self, offset: u64, len: usize) -> io::Result<()> {
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.size => Ok(()),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "access at {offset}+{len} past end of {} byte drive",
                    self.size
                ),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.img");
        let size = 1 << 30;
        let b = Backing::create(&path, size).unwrap();
        assert!(
            b.allocated_bytes().unwrap() < size / 100,
            "file isn't sparse"
        );

        let data = vec![0xa5u8; 4096];
        b.write_at(&data, 1 << 20).unwrap();
        let mut back = vec![0u8; 4096];
        b.read_at(&mut back, 1 << 20).unwrap();
        assert_eq!(back, data);

        b.punch_hole(1 << 20, 4096).unwrap();
        b.read_at(&mut back, 1 << 20).unwrap();
        assert!(back.iter().all(|&x| x == 0));
    }

    #[test]
    fn refuses_out_of_range() {
        let dir = tempfile::tempdir().unwrap();
        let b = Backing::create(&dir.path().join("d.img"), 8192).unwrap();
        let mut buf = [0u8; 4096];
        assert!(b.read_at(&mut buf, 8192).is_err());
        assert!(b.write_at(&buf, 4097).is_err());
    }

    #[test]
    fn create_wont_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.img");
        Backing::create(&path, 4096).unwrap();
        assert!(Backing::create(&path, 4096).is_err());
        assert!(Backing::open(&path, 8192).is_err());
        assert!(Backing::open(&path, 4096).is_ok());
    }
}
