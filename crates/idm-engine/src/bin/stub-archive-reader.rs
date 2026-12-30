//! The part of the app that reads an archive in a process of its own, by
//! itself: a test's program is not one of ours and cannot be asked to.

fn main() {
    idm_engine::archive_reader::ran_as_reader();
}
