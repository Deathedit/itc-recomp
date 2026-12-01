//! Start-up steps shared by the binary and the tests.

use std::sync::Once;

static TABLE: Once = Once::new();

/// Fills the function table from the guest crate's FUNCTIONS and installs
/// the unmapped-call handler (once).
pub fn init_function_table() {
    TABLE.call_once(|| {
        for f in guest::FUNCTIONS {
            let slot = abi::table_slot(f.addr).expect("guest function outside the table");
            unsafe { *slot = Some(f.func) };
        }
        abi::set_unmapped_handler(crate::debug::unmapped_handler);
        tracing::info!("[runtime] function table: {} guest functions", guest::FUNCTIONS.len());
    });
}

/// For tests: memory, the function table, unmapped calls that panic.
#[cfg(test)]
pub fn test_init() {
    crate::memory::init().unwrap();
    crate::debug::UNMAPPED_PANICS.store(true, std::sync::atomic::Ordering::Relaxed);
    init_function_table();
}
