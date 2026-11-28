#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[cfg(not(feature = "dhat-heap"))]
#[global_allocator]
static ALLOC: orbital_core::alloc_meter::CountingAlloc<mimalloc::MiMalloc> =
    orbital_core::alloc_meter::CountingAlloc::thread_only(mimalloc::MiMalloc);

fn main() -> anyhow::Result<()> {
    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::builder().trim_backtraces(None).build();
    #[cfg(not(feature = "dhat-heap"))]
    {
        orbital_core::alloc_meter::declare_installed();
        // SAFETY: mi_collect only walks and frees this process's own mimalloc heaps.
        orbital_core::alloc_meter::set_release(|| unsafe { libmimalloc_sys::mi_collect(true) });
    }
    orbital_cli::run()
}
