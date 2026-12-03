//! A System V shared memory segment, for pictures the X server writes.

/// Shared memory mapped here. The system removes it once nobody has it attached.
pub struct SharedMemory {
    key: i32,
    address: *mut u8,
    length: usize,
}

impl SharedMemory {
    /// None when the system refuses it.
    pub fn new(length: usize) -> Option<Self> {
        // SAFETY: plain System V calls; every return value is checked before use.
        unsafe {
            let key = libc::shmget(libc::IPC_PRIVATE, length, libc::IPC_CREAT | 0o600);
            if key < 0 {
                return None;
            }
            let address = libc::shmat(key, std::ptr::null(), 0);
            if address as isize == -1 {
                libc::shmctl(key, libc::IPC_RMID, std::ptr::null_mut());
                return None;
            }
            Some(Self {
                key,
                address: address.cast(),
                length,
            })
        }
    }

    pub fn key(&self) -> u32 {
        self.key as u32
    }

    pub fn len(&self) -> usize {
        self.length
    }

    /// Marks the segment for removal. Called once the server has attached it too, so it
    /// goes away with both sides even when this process is killed.
    pub fn remove_when_unused(&self) {
        // SAFETY: `key` is the segment this value made.
        unsafe { libc::shmctl(self.key, libc::IPC_RMID, std::ptr::null_mut()) };
    }

    /// Copies the first `length` bytes to `out`. The server must not be writing them: ask only after it
    /// has replied.
    pub fn copy_to(&self, length: usize, out: &mut Vec<u8>) {
        assert!(length <= self.length);
        // SAFETY: the mapping is `self.length` bytes and lives as long as `self`.
        let bytes = unsafe { std::slice::from_raw_parts(self.address, length) };
        out.clear();
        out.extend_from_slice(bytes);
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        // SAFETY: `address` came from shmat and is detached once.
        unsafe { libc::shmdt(self.address.cast()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_memory_is_zero_and_as_long_as_asked() {
        let memory = SharedMemory::new(100).unwrap();
        memory.remove_when_unused();
        assert_eq!(memory.len(), 100);
        let mut out = vec![1];
        memory.copy_to(50, &mut out);
        assert_eq!(out, [0; 50]);
    }
}
