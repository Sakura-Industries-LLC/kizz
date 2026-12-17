// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The patches that the tracer makes in the memory of traced processes, counted
//! by the calls in flight that share them, and restored when the last of those
//! calls returns.
//!
//! A patch replaces a range of bytes of one process at one address, such as the
//! destination address of a system call that the tracer redirects at the call's
//! entry. Several threads of a process can make calls that name the same bytes at
//! once, so a second patch with the same new bytes at the same place only counts
//! one more user, and the original bytes come back only at the release of the
//! last user. At that release the bytes in memory are compared with the ones that
//! the patch wrote: a difference means that another party changed them while the
//! patch was in place, which the release reports, and the original bytes are
//! restored all the same.
//!
//! The patches of a process are dropped, without being restored, when the process
//! ends or runs `exec`, because its memory is gone. Nothing here panics: every
//! failure of a read or a write is an [`io::Error`], and a thread that vanished is
//! an ordinary error.

use std::{collections::BTreeMap, io};

use libc::pid_t;

use crate::{decode::Inspect as _, sys};

/// The memory of a traced process, as a patch reads and writes it.
pub(crate) trait Memory {
    /// Fill `buffer` with the bytes at `address`.
    ///
    /// # Errors
    ///
    /// The error of the read, such as `EFAULT` for an unmapped address, or
    /// `EFAULT` too when only part of the range could be read.
    fn read(
        &self,
        address: u64,
        buffer: &mut [u8],
    ) -> io::Result<()>;

    /// Write `bytes` at `address`, also to a page that the process maps
    /// read-only.
    ///
    /// # Errors
    ///
    /// The error of the write, such as `EIO` for an unmapped address or `ESRCH`
    /// for a thread that is gone.
    fn write(
        &self,
        address: u64,
        bytes: &[u8],
    ) -> io::Result<()>;
}

impl Memory for sys::Thread {
    fn read(
        &self,
        address: u64,
        buffer: &mut [u8],
    ) -> io::Result<()> {
        let read = self.memory(address, buffer)?;
        if read == buffer.len() {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(libc::EFAULT))
        }
    }

    fn write(
        &self,
        address: u64,
        bytes: &[u8],
    ) -> io::Result<()> {
        self.write_memory(address, bytes)
    }
}

/// One patch in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Patch {
    /// The bytes that were at the address before the patch.
    original: Vec<u8>,
    /// The bytes that the patch wrote.
    written: Vec<u8>,
    /// The number of calls in flight that use the patch, at least 1.
    users: usize,
}

/// What the release of a patch did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Release {
    /// Another call still uses the patch, so the patched bytes stay.
    Shared,
    /// The last user released the patch, and the original bytes were written
    /// back. `changed` tells whether the bytes in memory differed from the ones
    /// that the patch wrote, because another party changed them in between.
    Restored {
        /// Whether the patched bytes had been changed before the release.
        changed: bool,
    },
}

/// The patches in flight, keyed by the process and the address that each
/// patches.
#[derive(Debug, Default)]
pub(crate) struct Patches {
    /// Each patch by its process and address.
    patches: BTreeMap<(pid_t, u64), Patch>,
}

impl Patches {
    /// Write `bytes` at `address` in the memory of the process `process`, through
    /// `memory`, a thread of that process, keeping the original bytes, and count
    /// one user of the patch. When the same bytes are already patched at that
    /// address, only one more user is counted.
    ///
    /// # Errors
    ///
    /// The error of reading the original bytes or of writing the new ones, after
    /// which the table is unchanged and the original bytes are written back as
    /// far as possible; `EBUSY` when the address is patched with other bytes, or
    /// when the range overlaps another patch of the process at another address,
    /// whose original and restore the new patch would corrupt; and `EOVERFLOW`
    /// when the count of users cannot grow.
    pub(crate) fn apply(
        &mut self,
        process: pid_t,
        memory: &impl Memory,
        address: u64,
        bytes: &[u8],
    ) -> io::Result<()> {
        if let Some(patch) = self.patches.get_mut(&(process, address)) {
            if patch.written != bytes {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            patch.users = patch
                .users
                .checked_add(1)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EOVERFLOW))?;
            return Ok(());
        }
        if self.overlaps(process, address, bytes.len()) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        let mut original = vec![0_u8; bytes.len()];
        memory.read(address, &mut original)?;
        if let Err(error) = memory.write(address, bytes) {
            // A write that failed may have changed part of the range. Writing the
            // original back is all that can be done; its own error adds nothing.
            memory.write(address, &original).ok();
            return Err(error);
        }
        self.patches.insert((process, address), Patch {
            original,
            written: bytes.to_vec(),
            users: 1,
        });
        Ok(())
    }

    /// Whether a patch of the process `process` at another address than
    /// `address` covers any of the `length` bytes from `address` on.
    fn overlaps(
        &self,
        process: pid_t,
        address: u64,
        length: usize,
    ) -> bool {
        let end = address.saturating_add(u64::try_from(length).unwrap_or(u64::MAX));
        self.patches
            .range((process, 0)..=(process, u64::MAX))
            .any(|(&(_, patched), patch)| {
                let patched_end =
                    patched.saturating_add(u64::try_from(patch.written.len()).unwrap_or(u64::MAX));
                patched != address && patched < end && address < patched_end
            })
    }

    /// Count one user less of the patch at `address` in the process `process`,
    /// and when it was the last one, compare the bytes in memory with the ones
    /// that the patch wrote and write the original bytes back, through `memory`, a
    /// thread of that process. The patch leaves the table whatever happens then.
    ///
    /// # Errors
    ///
    /// `ENOENT` when no patch is at that address; otherwise the error of reading
    /// the present bytes or of writing the original ones back, as when the
    /// process is gone.
    pub(crate) fn release(
        &mut self,
        process: pid_t,
        memory: &impl Memory,
        address: u64,
    ) -> io::Result<Release> {
        let key = (process, address);
        let patch = self
            .patches
            .get_mut(&key)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
        if patch.users > 1 {
            patch.users = patch.users.saturating_sub(1);
            return Ok(Release::Shared);
        }
        let Some(patch) = self.patches.remove(&key) else {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        };
        let mut present = vec![0_u8; patch.written.len()];
        let compared = memory.read(address, &mut present);
        memory.write(address, &patch.original)?;
        compared?;
        Ok(Release::Restored {
            changed: present != patch.written,
        })
    }

    /// Drop every patch of the process `process`, without writing anything,
    /// because the process ended or ran `exec`, so its memory is gone.
    pub(crate) fn forget(
        &mut self,
        process: pid_t,
    ) {
        self.patches.retain(|&(owner, _), _| owner != process);
    }

    /// Whether a patch of the process `process` at `address` is in flight and
    /// wrote exactly `bytes`: a call that names those bytes there shares it.
    pub(crate) fn holds(
        &self,
        process: pid_t,
        address: u64,
        bytes: &[u8],
    ) -> bool {
        self.patches
            .get(&(process, address))
            .is_some_and(|patch| patch.written == bytes)
    }

    /// Whether a patch of any process at `address` is in flight and wrote
    /// exactly `bytes`, which tells, without asking the kernel which process a
    /// thread belongs to, that a call may share it (see [`Patches::holds`]).
    pub(crate) fn holds_anywhere(
        &self,
        address: u64,
        bytes: &[u8],
    ) -> bool {
        self.patches
            .iter()
            .any(|(&(_, patched), patch)| patched == address && patch.written == bytes)
    }

    /// The patch in flight of the process `process` that the range of `length`
    /// bytes from `address` overlaps without being it, with its address and
    /// its original bytes, or `None`. Ranges are half-open, so adjacent ranges
    /// do not overlap, and a range of length 0 overlaps nothing; a range at the
    /// address of a patch with the patch's length is that patch, whatever the
    /// bytes, and a range at that address with another length is not.
    pub(crate) fn overlapped(
        &self,
        process: pid_t,
        address: u64,
        length: usize,
    ) -> Option<(u64, &[u8])> {
        self.patches
            .range((process, 0)..=(process, u64::MAX))
            .find(|(key, patch)| conflicts(key.1, patch, address, length))
            .map(|(key, patch)| (key.1, patch.original.as_slice()))
    }

    /// Whether the range of `length` bytes from `address` overlaps a patch in
    /// flight of any process without being it (see [`Patches::overlapped`]),
    /// which tells, without asking the kernel which process a thread belongs
    /// to, that a call may overlap one.
    pub(crate) fn overlapped_anywhere(
        &self,
        address: u64,
        length: usize,
    ) -> bool {
        self.patches
            .iter()
            .any(|(&(_, patched), patch)| conflicts(patched, patch, address, length))
    }

    /// Whether no patch is in flight, which spares a call the search for an
    /// overlap.
    pub(crate) fn is_empty(&self) -> bool {
        self.patches.is_empty()
    }
}

/// Whether the range of `length` bytes from `address` overlaps `patch`, at
/// `patched`, without being it: the same address and the same length.
fn conflicts(
    patched: u64,
    patch: &Patch,
    address: u64,
    length: usize,
) -> bool {
    let patch_length = patch.written.len();
    if length == 0 || (patched == address && patch_length == length) {
        return false;
    }
    let end = address.saturating_add(u64::try_from(length).unwrap_or(u64::MAX));
    let patched_end = patched.saturating_add(u64::try_from(patch_length).unwrap_or(u64::MAX));
    patched < end && address < patched_end
}

/// Tests of the counting and the comparison with a fake memory, and of the real
/// write with traced child processes.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and write notices"
)]
mod tests {
    use std::{
        cell::RefCell,
        hint::black_box,
        io::{Read as _, Write as _},
        os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        ptr,
    };

    use libc::c_int;

    use super::*;

    /// A fake memory of 64 bytes at the address 0x1000, in which every other
    /// address is unmapped.
    struct FakeMemory {
        /// The bytes from the address 0x1000 on.
        bytes: RefCell<Vec<u8>>,
    }

    /// The first address of the fake memory.
    const BASE: u64 = 0x1000;

    impl FakeMemory {
        /// A fake memory whose byte N is N.
        fn new() -> Self {
            Self {
                bytes: RefCell::new((0..64).collect()),
            }
        }

        /// The range of the vector for `length` bytes at `address`, or `EFAULT`.
        fn range(
            &self,
            address: u64,
            length: usize,
        ) -> io::Result<std::ops::Range<usize>> {
            let fault = || io::Error::from_raw_os_error(libc::EFAULT);
            let start = usize::try_from(address.checked_sub(BASE).ok_or_else(fault)?)
                .map_err(|_| fault())?;
            let end = start.checked_add(length).ok_or_else(fault)?;
            if end > self.bytes.borrow().len() {
                return Err(fault());
            }
            Ok(start..end)
        }

        /// The 4 bytes at `address`.
        fn at(
            &self,
            address: u64,
        ) -> Vec<u8> {
            let range = self.range(address, 4).unwrap();
            self.bytes.borrow()[range].to_vec()
        }
    }

    impl Memory for FakeMemory {
        fn read(
            &self,
            address: u64,
            buffer: &mut [u8],
        ) -> io::Result<()> {
            let range = self.range(address, buffer.len())?;
            buffer.copy_from_slice(&self.bytes.borrow()[range]);
            Ok(())
        }

        fn write(
            &self,
            address: u64,
            bytes: &[u8],
        ) -> io::Result<()> {
            let range = self.range(address, bytes.len())?;
            self.bytes.borrow_mut()[range].copy_from_slice(bytes);
            Ok(())
        }
    }

    /// A patch writes its bytes and the release of its only user restores the
    /// original, unchanged in between.
    #[test]
    fn a_patch_is_written_and_restored() {
        let memory = FakeMemory::new();
        let mut patches = Patches::default();
        patches.apply(7, &memory, 0x1004, &[9, 9, 9, 9]).unwrap();
        assert_eq!(memory.at(0x1004), [9, 9, 9, 9]);
        assert!(!patches.is_empty());
        assert_eq!(
            patches.release(7, &memory, 0x1004).unwrap(),
            Release::Restored { changed: false }
        );
        assert_eq!(memory.at(0x1004), [4, 5, 6, 7]);
        assert!(patches.is_empty());
    }

    /// Two users of one key: the bytes stay patched until the second release,
    /// then are the original.
    #[test]
    fn a_shared_patch_stays_until_its_last_user_releases_it() {
        let memory = FakeMemory::new();
        let mut patches = Patches::default();
        patches.apply(7, &memory, 0x1008, &[1, 2, 3, 4]).unwrap();
        patches.apply(7, &memory, 0x1008, &[1, 2, 3, 4]).unwrap();
        assert_eq!(
            patches.release(7, &memory, 0x1008).unwrap(),
            Release::Shared
        );
        assert_eq!(memory.at(0x1008), [1, 2, 3, 4]);
        assert_eq!(
            patches.release(7, &memory, 0x1008).unwrap(),
            Release::Restored { changed: false }
        );
        assert_eq!(memory.at(0x1008), [8, 9, 10, 11]);
        assert!(patches.is_empty());
    }

    /// A range that overlaps a patch in flight of the process from inside, from
    /// below, enclosing it, by one byte, or at its address with another length
    /// is an overlap that is not the patch; the same address and length is the
    /// patch; an adjacent range, a range of length 0 and a range of another
    /// process are not overlaps.
    #[test]
    fn a_range_that_overlaps_a_patch_without_being_it_is_reported() {
        let memory = FakeMemory::new();
        let mut patches = Patches::default();
        // The patch covers 0x1010..0x1018.
        patches.apply(7, &memory, 0x1010, &[1; 8]).unwrap();
        let original: Vec<u8> = (16..24).collect();
        for (address, length) in [
            (0x1012, 2),
            (0x100C, 8),
            (0x100C, 16),
            (0x1017, 1),
            (0x100F, 2),
            (0x1010, 4),
            (0x1010, 16),
        ] {
            assert_eq!(
                patches.overlapped(7, address, length),
                Some((0x1010, original.as_slice())),
                "{address:#x} {length}"
            );
            assert!(patches.overlapped_anywhere(address, length));
        }
        for (address, length) in [(0x1010, 8), (0x1008, 8), (0x1018, 4), (0x1012, 0)] {
            assert_eq!(
                patches.overlapped(7, address, length),
                None,
                "{address:#x} {length}"
            );
            assert!(!patches.overlapped_anywhere(address, length));
        }
        assert_eq!(patches.overlapped(8, 0x1012, 2), None);
    }

    /// A release after another party rewrote the bytes reports the change and
    /// still restores the original.
    #[test]
    fn a_release_reports_bytes_changed_in_between() {
        let memory = FakeMemory::new();
        let mut patches = Patches::default();
        patches.apply(7, &memory, 0x1000, &[0xAA; 4]).unwrap();
        memory.write(0x1002, &[0xBB]).unwrap();
        assert_eq!(
            patches.release(7, &memory, 0x1000).unwrap(),
            Release::Restored { changed: true }
        );
        assert_eq!(memory.at(0x1000), [0, 1, 2, 3]);
        assert!(patches.is_empty());
    }

    /// Other bytes at a patched address are refused and change nothing; the same
    /// address in another process is another patch.
    #[test]
    fn patches_are_keyed_by_process_and_address() {
        let memory = FakeMemory::new();
        let mut patches = Patches::default();
        patches.apply(7, &memory, 0x1010, &[1; 4]).unwrap();
        let busy = patches.apply(7, &memory, 0x1010, &[2; 4]).unwrap_err();
        assert_eq!(busy.raw_os_error(), Some(libc::EBUSY));
        assert_eq!(memory.at(0x1010), [1; 4]);
        let other = FakeMemory::new();
        patches.apply(8, &other, 0x1010, &[3; 4]).unwrap();
        assert_eq!(
            patches.release(7, &memory, 0x1010).unwrap(),
            Release::Restored { changed: false }
        );
        assert_eq!(memory.at(0x1010), [16, 17, 18, 19]);
        assert_eq!(other.at(0x1010), [3; 4]);
        patches.forget(8);
        assert!(patches.is_empty());
        let missing = patches.release(8, &other, 0x1010).unwrap_err();
        assert_eq!(missing.raw_os_error(), Some(libc::ENOENT));
    }

    /// A patch whose range overlaps another patch of the same process at another
    /// address, from either side, is refused and changes nothing; adjacent
    /// ranges and overlaps in another process are patched.
    #[test]
    fn overlapping_patches_of_one_process_are_refused() {
        let memory = FakeMemory::new();
        let mut patches = Patches::default();
        patches.apply(7, &memory, 0x1010, &[1; 8]).unwrap();
        for (address, length) in [(0x1014, 4), (0x100C, 8), (0x1008, 32), (0x1017, 1)] {
            let busy = patches
                .apply(7, &memory, address, &vec![2; length])
                .unwrap_err();
            assert_eq!(busy.raw_os_error(), Some(libc::EBUSY), "{address:#x}");
        }
        assert_eq!(memory.at(0x1008), [8, 9, 10, 11]);
        assert_eq!(memory.at(0x100C), [12, 13, 14, 15]);
        assert_eq!(memory.at(0x1018), [24, 25, 26, 27]);
        patches.apply(7, &memory, 0x1018, &[3; 4]).unwrap();
        patches.apply(7, &memory, 0x100C, &[4; 4]).unwrap();
        let other = FakeMemory::new();
        patches.apply(8, &other, 0x1014, &[5; 4]).unwrap();
        for address in [0x1010, 0x1018, 0x100C] {
            assert_eq!(
                patches.release(7, &memory, address).unwrap(),
                Release::Restored { changed: false }
            );
        }
        assert_eq!(*memory.bytes.borrow(), (0..64).collect::<Vec<u8>>());
    }

    /// A patch in flight is held at its process and address with the bytes that
    /// it wrote, and anywhere at that address, but not with other bytes, at
    /// another address or in another process, nor after its release.
    #[test]
    fn a_patch_in_flight_is_held_with_its_written_bytes() {
        let memory = FakeMemory::new();
        let mut patches = Patches::default();
        patches.apply(7, &memory, 0x1010, &[1; 4]).unwrap();
        assert!(patches.holds(7, 0x1010, &[1; 4]));
        assert!(patches.holds_anywhere(0x1010, &[1; 4]));
        assert!(!patches.holds(7, 0x1010, &[2; 4]));
        assert!(!patches.holds(8, 0x1010, &[1; 4]));
        assert!(!patches.holds(7, 0x1014, &[1; 4]));
        assert!(!patches.holds_anywhere(0x1010, &[2; 4]));
        assert!(!patches.holds_anywhere(0x1014, &[1; 4]));
        patches.release(7, &memory, 0x1010).unwrap();
        assert!(!patches.holds(7, 0x1010, &[1; 4]));
        assert!(!patches.holds_anywhere(0x1010, &[1; 4]));
    }

    /// A patch that cannot be read or written fails and leaves the table empty.
    #[test]
    fn a_failed_patch_leaves_nothing() {
        let memory = FakeMemory::new();
        let mut patches = Patches::default();
        let error = patches.apply(7, &memory, 0x2000, &[1; 4]).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EFAULT));
        let error = patches.apply(7, &memory, 0x103E, &[1; 4]).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EFAULT));
        assert!(patches.is_empty());
        assert_eq!(
            memory.bytes.borrow().as_slice(),
            FakeMemory::new().bytes.borrow().as_slice()
        );
    }

    /// `forget` drops the patches of one process only, and writes nothing.
    #[test]
    fn forget_drops_the_patches_of_one_process() {
        let memory = FakeMemory::new();
        let mut patches = Patches::default();
        patches.apply(7, &memory, 0x1000, &[1; 4]).unwrap();
        patches.apply(7, &memory, 0x1020, &[2; 4]).unwrap();
        patches.apply(8, &memory, 0x1030, &[3; 4]).unwrap();
        patches.forget(7);
        assert_eq!(memory.at(0x1000), [1; 4]);
        assert_eq!(
            patches.release(8, &memory, 0x1030).unwrap(),
            Release::Restored { changed: false }
        );
        assert!(patches.is_empty());
    }

    /// The bytes that the real tests patch: 16 bytes, as large as a
    /// `sockaddr_in6` without its scope.
    const ORIGINAL: [u8; 16] = *b"original-bytes!!";
    /// The bytes that the real tests write over [`ORIGINAL`].
    const PATCHED: [u8; 16] = *b"PATCHED-BYTES-16";

    /// Whether `error` is one that a seccomp filter installed before the tests
    /// gives for a refused call, and `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS` is `1`, so
    /// the test is skipped with a notice.
    fn skipped(error: &io::Error) -> bool {
        let skip =
            std::env::var_os("KIZZ_TEST_SKIP_BLOCKED_SYSCALLS").is_some_and(|value| value == "1");
        if skip && matches!(error.raw_os_error(), Some(libc::EPERM | libc::ENOSYS)) {
            writeln!(
                io::stderr(),
                "NOTICE: the write to tracee memory was refused ({error}), as when a \
                 seccomp filter installed before kizz's own refuses it, so \
                 KIZZ_TEST_SKIP_BLOCKED_SYSCALLS=1 skipped the test"
            )
            .ok();
            return true;
        }
        false
    }

    /// A traced child process of this test.
    struct Child {
        /// Its process ID.
        pid: pid_t,
        /// The read end of the pipe to which it writes the bytes it reads.
        report: std::fs::File,
    }

    impl Child {
        /// Fork a child that asks to be traced, stops, and then, at each of two
        /// resumptions, writes the 16 bytes at `address` to a pipe and stops
        /// again, and then exits. The child makes only async-signal-safe calls.
        fn start(address: u64) -> Self {
            let mut fds: [c_int; 2] = [0; 2];
            // SAFETY: `fds` holds room for the two descriptors.
            assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            // SAFETY: the pipe returned two open descriptors that nothing else owns.
            let (read, write) =
                unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
            let source = ptr::without_provenance::<libc::c_void>(usize::try_from(address).unwrap());
            // SAFETY: the child calls only `ptrace`, `raise`, `write` and `_exit`,
            // which are async-signal-safe, and reads memory that it inherited.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "{}", io::Error::last_os_error());
            if pid == 0 {
                // SAFETY: as above; `source` names 16 readable bytes that the
                // child inherited from the test.
                unsafe {
                    libc::ptrace(libc::PTRACE_TRACEME, 0, ptr::null_mut::<libc::c_void>(), 0);
                    libc::raise(libc::SIGSTOP);
                    for _ in 0..2 {
                        libc::write(write.as_raw_fd(), source, ORIGINAL.len());
                        libc::raise(libc::SIGSTOP);
                    }
                    libc::_exit(0);
                }
            }
            drop(write);
            let child = Self {
                pid,
                report: std::fs::File::from(read),
            };
            child.await_stop();
            child
        }

        /// Wait until the child stops.
        fn await_stop(&self) {
            let status = sys::wait_for(self.pid).unwrap();
            assert!(
                libc::WIFSTOPPED(status),
                "the child did not stop: {status:#x}"
            );
        }

        /// Let the child run on to its next stop, and return the 16 bytes it read.
        fn bytes_read(&mut self) -> [u8; 16] {
            sys::resume(self.pid, 0).unwrap();
            let mut bytes = [0_u8; 16];
            self.report.read_exact(&mut bytes).unwrap();
            self.await_stop();
            bytes
        }

        /// Let the child read once more, stop and exit, and return the bytes it
        /// read.
        fn last_bytes_read(mut self) -> [u8; 16] {
            let bytes = self.bytes_read();
            sys::resume(self.pid, 0).unwrap();
            let status = sys::wait_for(self.pid).unwrap();
            assert!(
                libc::WIFEXITED(status),
                "the child did not exit: {status:#x}"
            );
            // The child was collected, so its ID no longer names it.
            self.pid = 0;
            bytes
        }
    }

    impl Drop for Child {
        fn drop(&mut self) {
            if self.pid > 0 {
                // SAFETY: the child has not been collected, so its ID still names it.
                unsafe { libc::kill(self.pid, libc::SIGKILL) };
                sys::wait_for(self.pid).ok();
            }
        }
    }

    /// Patch the 16 bytes at `address` in a traced child, see that the child
    /// reads the patched bytes during the patch and the original bytes after the
    /// release, and that the bytes of this process never change.
    fn patch_in_child(address: u64) {
        let mut child = Child::start(address);
        let thread = sys::Thread(child.pid);
        let mut patches = Patches::default();
        if let Err(error) = patches.apply(child.pid, &thread, address, &PATCHED) {
            assert!(skipped(&error), "the patch failed: {error}");
            return;
        }
        assert_eq!(child.bytes_read(), PATCHED);
        assert_eq!(
            patches.release(child.pid, &thread, address).unwrap(),
            Release::Restored { changed: false }
        );
        assert!(patches.is_empty());
        assert_eq!(child.last_bytes_read(), ORIGINAL);
    }

    /// The address of the first byte of `bytes`.
    fn address_of(bytes: &[u8]) -> u64 {
        u64::try_from(bytes.as_ptr().addr()).unwrap()
    }

    /// 16 bytes in a page that the child maps read-only are patched and
    /// restored.
    #[test]
    fn a_read_only_page_is_patched_and_restored() {
        // SAFETY: an anonymous private mapping of one page, at an address the
        // kernel chooses, touches no existing memory.
        let page = unsafe {
            libc::mmap(
                ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(page, libc::MAP_FAILED, "{}", io::Error::last_os_error());
        // SAFETY: the page is writable and 4096 bytes long, and the offset 100
        // leaves room for the 16 bytes.
        let bytes = unsafe { std::slice::from_raw_parts_mut(page.cast::<u8>().add(100), 16) };
        bytes.copy_from_slice(&ORIGINAL);
        // SAFETY: the page is the mapping made above.
        assert_eq!(unsafe { libc::mprotect(page, 4096, libc::PROT_READ) }, 0);
        let address = address_of(bytes);
        patch_in_child(address);
        assert_eq!(bytes, &ORIGINAL);
        // SAFETY: the page is the mapping made above, and nothing uses it now.
        assert_eq!(unsafe { libc::munmap(page, 4096) }, 0);
    }

    /// 16 bytes on the child's stack are patched and restored.
    #[test]
    fn stack_bytes_are_patched_and_restored() {
        let bytes = black_box(ORIGINAL);
        let address = address_of(&bytes);
        patch_in_child(address);
        assert_eq!(black_box(bytes), ORIGINAL);
    }

    /// The word-by-word fallback writes only the given range, also across a
    /// word boundary.
    #[test]
    fn the_word_fallback_changes_only_the_range() {
        let bytes = black_box(ORIGINAL);
        // From the byte 5 on, 7 bytes, which cross a word boundary wherever the
        // array lies.
        let address = address_of(&bytes).checked_add(5).unwrap();
        let mut child = Child::start(address_of(&bytes));
        let thread = sys::Thread(child.pid);
        if let Err(error) = thread.poke_memory(address, b"1234567") {
            assert!(skipped(&error), "the fallback failed: {error}");
            return;
        }
        let mut expected = ORIGINAL;
        expected[5..12].copy_from_slice(b"1234567");
        assert_eq!(child.bytes_read(), expected);
    }

    /// A write to an unmapped address, and one to a process that already
    /// exited, fail and leave the table empty.
    #[test]
    fn unmapped_and_exited_targets_fail() {
        let bytes = black_box(ORIGINAL);
        let child = Child::start(address_of(&bytes));
        let thread = sys::Thread(child.pid);
        let mut patches = Patches::default();
        assert!(patches.apply(child.pid, &thread, 8, &PATCHED).is_err());
        assert!(thread.write_memory(8, &PATCHED).is_err());
        assert!(patches.is_empty());
        drop(child);

        // SAFETY: the child only calls `_exit`.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "{}", io::Error::last_os_error());
        if pid == 0 {
            // SAFETY: `_exit` ends the child at once.
            unsafe { libc::_exit(0) };
        }
        let status = sys::wait_for(pid).unwrap();
        assert!(libc::WIFEXITED(status));
        let gone = sys::Thread(pid);
        assert!(
            patches
                .apply(pid, &gone, address_of(&bytes), &PATCHED)
                .is_err()
        );
        assert!(gone.write_memory(address_of(&bytes), &PATCHED).is_err());
        assert!(patches.is_empty());
    }
}
