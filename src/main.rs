//! StormBlock — Pure Rust Enterprise Block Storage Engine.
//!
//! The binary is a wrapper: the command line lives in the library
//! (`stormblock::cli`), where it is compiled and tested once (#209).

fn main() -> anyhow::Result<()> {
    // A serving engine runs from memory no volume backs (#805): before the
    // runtime, while this is the only thread.
    stormblock::selfimage::exec_from_memory();
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(stormblock::cli::run())
}
