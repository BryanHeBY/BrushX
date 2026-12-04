pub(crate) fn get_hostname() -> std::io::Result<std::ffi::OsString> {
    crate::sys::hostname::get()
}

pub(crate) const fn is_connected_socket(_file: &crate::openfiles::OpenFile) -> bool {
    false
}
