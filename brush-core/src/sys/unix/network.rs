pub(crate) fn get_hostname() -> std::io::Result<std::ffi::OsString> {
    crate::sys::hostname::get()
}

pub(crate) fn is_connected_socket(file: &crate::openfiles::OpenFile) -> bool {
    use std::os::fd::AsRawFd as _;
    let Ok(fd) = file.try_borrow_as_fd() else {
        return false;
    };
    let mut address = std::mem::MaybeUninit::<libc::sockaddr_storage>::uninit();
    let Ok(mut size) = libc::socklen_t::try_from(std::mem::size_of_val(&address)) else {
        return false;
    };
    // SAFETY: address has space for any socket family and size describes that buffer.
    unsafe { libc::getpeername(fd.as_raw_fd(), address.as_mut_ptr().cast(), &raw mut size) == 0 }
}
