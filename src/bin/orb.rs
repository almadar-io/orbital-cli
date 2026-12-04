#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[cfg(not(feature = "dhat-heap"))]
#[global_allocator]
static ALLOC: orbital_core::alloc_meter::CountingAlloc<mimalloc::MiMalloc> =
    orbital_core::alloc_meter::CountingAlloc::with_totals(mimalloc::MiMalloc); // DIAG-MEM

fn main() -> anyhow::Result<()> {
    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::builder().trim_backtraces(None).build();
    #[cfg(not(feature = "dhat-heap"))]
    {
        // mimalloc v3, set before the server allocates: return freed memory to the OS promptly. Without these the orb held
        // 1.6 GB idle after a load run on the box (pages left by ended worker threads, partly used transparent huge pages).
        // SAFETY: mi_option_set only stores an option value; the numbers are mimalloc v3's mi_option_e entries.
        unsafe {
            const PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;
            const ARENA_PURGE_MULT: libmimalloc_sys::mi_option_t = 24;
            const PAGE_RECLAIM_ON_FREE: libmimalloc_sys::mi_option_t = 35;
            const ALLOW_THP: libmimalloc_sys::mi_option_t = 43;
            libmimalloc_sys::mi_option_set(ALLOW_THP, 0);
            libmimalloc_sys::mi_option_set(PURGE_DELAY, 0);
            libmimalloc_sys::mi_option_set(ARENA_PURGE_MULT, 1);
            libmimalloc_sys::mi_option_set(PAGE_RECLAIM_ON_FREE, 1);
        }
        orbital_core::alloc_meter::declare_installed();
        // SAFETY: mi_collect only walks and frees this process's own mimalloc heaps.
        orbital_core::alloc_meter::set_release(|| unsafe { libmimalloc_sys::mi_collect(true) });
    }
    orbital_cli::run()
}
