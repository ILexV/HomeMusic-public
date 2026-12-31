use super::*;

const RESERVE: u64 = 128 * MIB;
const LOW: &str = "Загрузка остановлена: оставляем на диске не менее 128 МиБ свободного места";

#[cfg(unix)]
pub(crate) fn available(root: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(root.as_os_str().as_bytes()).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL-terminated; on success statvfs initialized the whole structure.
    let stats = unsafe {
        if libc::statvfs(path.as_ptr(), info.as_mut_ptr()) != 0 { return None; }
        info.assume_init()
    };
    Some((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

#[cfg(windows)]
pub(crate) fn available(root: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
    let mut bytes = 0;
    // SAFETY: path is NUL-terminated and the only requested output points to a live u64.
    let ok = unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut bytes, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(bytes)
}

fn headroom(free: u64, incoming: u64) -> Result<(), String> {
    if free.checked_sub(incoming).is_some_and(|remaining| remaining >= RESERVE) { Ok(()) }
    else { Err(LOW.into()) }
}

pub(super) fn check(root: &Path, incoming: u64) -> Result<(), String> {
    headroom(available(root).ok_or("Не удалось проверить свободное место на диске")?, incoming)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reserve_is_kept_even_for_a_bogus_content_length() {
        assert!(headroom(RESERVE + 1024, 1024).is_ok());
        assert!(headroom(RESERVE + 1023, 1024).is_err());
        assert!(headroom(u64::MAX, u64::MAX).is_err());
    }
}
