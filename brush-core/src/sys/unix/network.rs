pub(crate) fn get_hostname() -> std::io::Result<std::ffi::OsString> {
    crate::sys::hostname::get()
}

pub(crate) fn is_connected_socket(file: &crate::openfiles::OpenFile) -> bool {
    use std::os::fd::AsRawFd as _;
    let Ok(fd) = file.try_borrow_as_fd() else {
        return false;
    };
    let mut address = std::mem::MaybeUninit::<libc::sockaddr_storage>::uninit();
    let mut size = std::mem::size_of_val(&address) as libc::socklen_t;
    // SAFETY: address has space for any socket family and size describes that buffer.
    unsafe { libc::getpeername(fd.as_raw_fd(), address.as_mut_ptr().cast(), &raw mut size) == 0 }
}
