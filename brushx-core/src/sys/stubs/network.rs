pub(crate) fn get_hostname() -> std::io::Result<std::ffi::OsString> {
    Ok("".into())
}

pub(crate) const fn is_connected_socket(_file: &crate::openfiles::OpenFile) -> bool {
    false
}
