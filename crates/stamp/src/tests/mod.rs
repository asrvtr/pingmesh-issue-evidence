//! Pure unit tests: upstream's own golden wire vectors, short replies and timestamps. No
//! sockets, no network, so they run in the `--lib` job that needs no Docker.

mod fixtures;
mod short_replies;
mod timestamps;
mod vectors;
