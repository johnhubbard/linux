// SPDX-License-Identifier: GPL-2.0

//! GSP-RM log buffers.

use kernel::{
    debugfs,
    device,
    dma::Coherent,
    fs::file,
    io::{
        io_project,
        Io, //
    },
    prelude::*,
    str::CString,
    sync::barrier::{
        dma_mb,
        Read, //
    },
    uaccess::UserSliceWriter, //
};

use zerocopy_derive::Immutable;

use crate::{
    firmware::tlv::Tlv,
    gpu::Spec,
    gsp::{
        LibosMemoryRegionInitArgument,
        LibosWriter,
        PteArray,
        GSP_PAGE_SIZE, //
    },
    NovaCoreModule, //
};

/// Number of GSP pages to use in a RM log buffer.
const RM_LOG_BUFFER_NUM_PAGES: usize = 0x10;

const BUILD_ID_MAX_LENGTH: usize = 32;

/// Size of the task prefix in bytes, including the terminating NULL byte.
const TASK_NAME_MAX_LENGTH: usize = 8;

/// LibOS log header for one task's debugfs dump.
///
/// The build ID identifies the firmware image. The decoder uses the task prefix to find
/// the task's log metadata in that image.
#[repr(C)]
#[derive(Clone, Copy, IntoBytes, Immutable)]
struct LogBufferHeader {
    /// Architecture field of `NV_PMC_BOOT_42`.
    gpu_arch: u32,
    /// Implementation field of `NV_PMC_BOOT_42`.
    gpu_impl: u32,
    /// Version of the LibOS log format.
    version: u32,
    /// Length of the build ID in bytes, excluding padding.
    build_id_length: u32,
    /// NULL-terminated name of the task that wrote the log.
    task_prefix: [u8; TASK_NAME_MAX_LENGTH],
    /// Offset in nanoseconds that the decoder adds to each local timestamp.
    local_to_global_timer_delta: u64,
    /// GNU build ID of the firmware image followed by zero padding.
    build_id: [u8; BUILD_ID_MAX_LENGTH],
    /// Flags that describe the encoding of the log entries.
    flags: u32,
    reserved: u32,
}

static_assert!(size_of::<LogBufferHeader>() == 72);

impl LogBufferHeader {
    const VERSION: u32 = 2;
    /// The task ID, entry size and offset into the firmware's logging section share one word.
    const FLAG_PACKED_METADATA: u32 = 0x1;

    /// Creates a log header with an empty task prefix.
    ///
    /// # Errors
    ///
    /// - `EINVAL` if the build ID is missing or exceeds the 32-byte field.
    /// - `ENODATA` if the build ID is empty.
    fn new(spec: Spec, tlv: &Tlv<'_>) -> Result<Self> {
        let id = tlv.get_bytes(b"BLID")?;
        let mut build_id = [0; BUILD_ID_MAX_LENGTH];
        build_id
            .get_mut(..id.len())
            .ok_or(EINVAL)?
            .copy_from_slice(id);

        Ok(Self {
            gpu_arch: u32::from(spec.chipset.arch()),
            gpu_impl: u32::from(spec.implementation),
            version: Self::VERSION,
            build_id_length: u32::try_from(id.len())?,
            task_prefix: [0; TASK_NAME_MAX_LENGTH],
            local_to_global_timer_delta: 0,
            build_id,
            flags: Self::FLAG_PACKED_METADATA,
            reserved: 0,
        })
    }
}

/// The logging buffers are byte queues that contain encoded printf-like
/// messages from GSP-RM.  They need to be decoded by a special application
/// that can parse the buffers.
///
/// The 'loginit' buffer contains logs from early GSP-RM init and
/// exception dumps.  The 'logrm' buffer contains the subsequent logs. Both are
/// written to directly by GSP-RM and can be any multiple of GSP_PAGE_SIZE.
///
/// The physical address map for the log buffer is stored in the buffer
/// itself, starting with offset 1. Offset 0 contains the "put" pointer (pp).
/// Initially, pp is equal to 0. If the buffer has valid logging data in it,
/// then pp points to index into the buffer where the next logging entry will
/// be written. Therefore, the logging data is valid if:
///   1 <= pp < sizeof(buffer)/sizeof(u64)
struct LogBuffer<'a, const NUM_PAGES: usize> {
    /// Present only if the firmware metadata includes a usable build ID.
    dump_header: Option<LogBufferHeader>,
    /// DMA buffer for the log entries, without the dump header.
    dma_buffer: Coherent<'a, [[u8; GSP_PAGE_SIZE]; NUM_PAGES]>,
}

/// A log buffer at the default size, [`RM_LOG_BUFFER_NUM_PAGES`] pages.
///
/// Matches the registry defaults for the init, interrupt, RM and MNOC tasks
/// (`NV_REG_STR_RM_GSP_LOG_BUFFER_SIZE_TASK_*_DEFAULT`).
type TaskLogBuffer<'a> = LogBuffer<'a, RM_LOG_BUFFER_NUM_PAGES>;

/// A single-page log buffer, the size of the logs of the root task and of the RM state monitor
/// task.
type SmallLogBuffer<'a> = LogBuffer<'a, 1>;

impl<'a, const NUM_PAGES: usize> LogBuffer<'a, NUM_PAGES> {
    /// Allocates a DMA buffer for `task` and sets the task prefix in the dump header.
    fn new<const N: usize>(
        dev: &'a device::Device<device::Bound>,
        mut dump_header: Option<LogBufferHeader>,
        task: &[u8; N],
    ) -> Result<Self> {
        // LibOS requires a NULL byte after the task prefix.
        const_assert!(N < TASK_NAME_MAX_LENGTH);
        if let Some(header) = &mut dump_header {
            header.task_prefix[..N].copy_from_slice(task);
        }

        let dma_buffer = Coherent::zeroed(dev, GFP_KERNEL)?;
        let start_addr = dma_buffer.dma_address();

        let pte_view = io_project!(
            dma_buffer,
            [build: 0][build: size_of::<u64>()..][build: ..NUM_PAGES * size_of::<u64>()]
        )
        .try_cast::<PteArray<NUM_PAGES>>()?;
        PteArray::init(pte_view, start_addr)?;

        Ok(Self {
            dump_header,
            dma_buffer,
        })
    }

    /// Copies the optional header and the log buffer into a single debugfs dump.
    ///
    /// Returns an empty vector if the put pointer is zero, even if the buffer has a header.
    fn snapshot(&self) -> Result<VVec<u8>> {
        let put = io_project!(self.dma_buffer, [build: 0][build: ..size_of::<u64>()])
            .try_cast::<u64>()?
            .read_val();
        if put == 0 {
            return Ok(VVec::new());
        }

        // ORDERING: LOAD->LOAD ordering needed to order the "put" read before the data read, as a
        // GSP that failed to boot may still be writing.
        dma_mb(Read);

        let header = self.dump_header.as_slice().as_bytes();
        let mut snapshot = VVec::zeroed(header.len() + NUM_PAGES * GSP_PAGE_SIZE, GFP_KERNEL)?;
        let (prefix, log) = snapshot.split_at_mut(header.len());
        prefix.copy_from_slice(header);

        for (i, page) in log.chunks_exact_mut(GSP_PAGE_SIZE).enumerate() {
            // PANIC: `log` contains exactly `NUM_PAGES` pages, so `i` is in bounds.
            io_project!(self.dma_buffer, [panic: i][build: ..]).copy_to_slice(page);
        }

        // The copy reads "put" again, unordered against the data, so keep the value read above.
        log[..size_of::<u64>()].copy_from_slice(&put.to_ne_bytes());

        Ok(snapshot)
    }
}

impl<const NUM_PAGES: usize> debugfs::BinaryWriter for LogBuffer<'_, NUM_PAGES> {
    fn write_to_slice(
        &self,
        writer: &mut UserSliceWriter,
        offset: &mut file::Offset,
    ) -> Result<usize> {
        let header = self.dump_header.as_slice().as_bytes();
        let mut pos = *offset;
        let mut written = writer.write_slice_file(header, &mut pos)?;

        if !writer.is_empty() {
            // Offset zero in the DMA buffer corresponds to the first byte after the header.
            pos -= i64::try_from(header.len())?;
            written += self.dma_buffer.write_to_slice(writer, &mut pos)?;
        }

        *offset += i64::try_from(written)?;
        Ok(written)
    }
}

/// The log buffers to which GSP-RM writes its debug output, one per LIBOS3 task.
///
/// The r000 firmware runs LIBOS3 on GA102 and later, and LIBOS2 on Turing and GA100. LIBOS2 maps
/// only the init and RM log buffers, and skips the names that it does not have.
pub(super) struct LogBuffers<'a> {
    /// Device the buffers belong to.
    dev: &'a device::Device<device::Bound>,
    /// Init log buffer.
    loginit: TaskLogBuffer<'a>,
    /// Interrupts log buffer.
    logintr: TaskLogBuffer<'a>,
    /// RM log buffer.
    logrm: TaskLogBuffer<'a>,
    /// MNOC log buffer.
    logmnoc: TaskLogBuffer<'a>,
    /// Root task log buffer.
    logroot: SmallLogBuffer<'a>,
    /// RM state monitor task log buffer.
    logrmon: SmallLogBuffer<'a>,
}

impl<'a> LogBuffers<'a> {
    /// Allocates the GSP log buffers and prepares their debugfs headers.
    ///
    /// If the build ID is missing, empty or too long, debugfs provides the raw buffers.
    pub(super) fn new(
        dev: &'a device::Device<device::Bound>,
        spec: Spec,
        tlv: &Tlv<'_>,
    ) -> Result<Self> {
        let header = LogBufferHeader::new(spec, tlv)
            .inspect_err(|_| dev_warn!(dev, "Invalid GSP build ID, omitting log headers\n"))
            .ok();

        Ok(Self {
            dev,
            loginit: TaskLogBuffer::new(dev, header, b"INIT")?,
            logintr: TaskLogBuffer::new(dev, header, b"INTR")?,
            logrm: TaskLogBuffer::new(dev, header, b"RM")?,
            logmnoc: TaskLogBuffer::new(dev, header, b"MNOC")?,
            logroot: SmallLogBuffer::new(dev, header, b"ROOT")?,
            logrmon: SmallLogBuffer::new(dev, header, b"RMON")?,
        })
    }

    /// Appends the log buffers to `libos`, under the names that GSP-RM looks them up by.
    pub(super) fn init_arguments(&self, libos: &mut LibosWriter<'_>) -> Result {
        libos.push(LibosMemoryRegionInitArgument::new(
            "LOGINIT",
            &self.loginit.dma_buffer,
        ))?;
        libos.push(LibosMemoryRegionInitArgument::new(
            "LOGINTR",
            &self.logintr.dma_buffer,
        ))?;
        libos.push(LibosMemoryRegionInitArgument::new(
            "LOGRM",
            &self.logrm.dma_buffer,
        ))?;
        libos.push(LibosMemoryRegionInitArgument::new(
            "LOGMNOC",
            &self.logmnoc.dma_buffer,
        ))?;
        libos.push(LibosMemoryRegionInitArgument::new(
            "LOGROOT",
            &self.logroot.dma_buffer,
        ))?;
        libos.push(LibosMemoryRegionInitArgument::new(
            "LOGRMON",
            &self.logrmon.dma_buffer,
        ))
    }

    /// Exposes the buffers in debugfs, in a directory named after their device.
    pub(super) fn into_debugfs_scope(self) -> impl PinInit<debugfs::Scope<Self>> + 'a {
        let dev = self.dev;
        let data = NovaCoreModule::debugfs_data(dev);

        // Retained copies of an earlier run use the same directory.
        data.retained_logs().lock().remove(dev.name());

        data.root().scope(self, dev.name(), |logs, dir| {
            dir.read_binary_file(c"loginit", &logs.loginit);
            dir.read_binary_file(c"logintr", &logs.logintr);
            dir.read_binary_file(c"logrm", &logs.logrm);
            dir.read_binary_file(c"logmnoc", &logs.logmnoc);
            dir.read_binary_file(c"logroot", &logs.logroot);
            dir.read_binary_file(c"logrmon", &logs.logrmon);
        })
    }

    /// Exposes copies of the buffers in their place, if `gsp_keep_logs` is set.
    fn retain(&self) -> Result {
        if !crate::module_parameters::gsp_keep_logs.value() {
            return Ok(());
        }

        let logs = RetainedLogBuffers {
            name: CString::try_from_fmt(fmt!("{}", self.dev.name()))?,
            loginit: self.loginit.snapshot()?,
            logintr: self.logintr.snapshot()?,
            logrm: self.logrm.snapshot()?,
            logmnoc: self.logmnoc.snapshot()?,
            logroot: self.logroot.snapshot()?,
            logrmon: self.logrmon.snapshot()?,
        };

        if logs.is_empty() {
            return Ok(());
        }

        let scope = KBox::<debugfs::Scope<RetainedLogBuffers>>::new_uninit(GFP_KERNEL)?;
        let data = NovaCoreModule::debugfs_data(self.dev);
        let root = data.root();
        let mut retained = data.retained_logs().lock();
        retained.remove(self.dev.name());

        let scope = scope.write_pin_init(root.scope(logs, self.dev.name(), |logs, dir| {
            if !logs.loginit.is_empty() {
                dir.read_binary_file(c"loginit", &logs.loginit);
            }
            if !logs.logintr.is_empty() {
                dir.read_binary_file(c"logintr", &logs.logintr);
            }
            if !logs.logrm.is_empty() {
                dir.read_binary_file(c"logrm", &logs.logrm);
            }
            if !logs.logmnoc.is_empty() {
                dir.read_binary_file(c"logmnoc", &logs.logmnoc);
            }
            if !logs.logroot.is_empty() {
                dir.read_binary_file(c"logroot", &logs.logroot);
            }
            if !logs.logrmon.is_empty() {
                dir.read_binary_file(c"logrmon", &logs.logrmon);
            }
        }))?;

        retained.push(scope)
    }
}

impl Drop for LogBuffers<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.retain() {
            dev_warn!(self.dev, "failed to retain GSP-RM log buffers: {:?}\n", e);
        }
    }
}

/// Copies of the log buffers of a GPU that is no longer bound.
struct RetainedLogBuffers {
    /// Name of the device, which also names the debugfs directory.
    name: CString,
    /// Init log buffer, empty if never written to.
    loginit: VVec<u8>,
    /// Interrupts log buffer, empty if never written to.
    logintr: VVec<u8>,
    /// RM log buffer, empty if never written to.
    logrm: VVec<u8>,
    /// MNOC log buffer, empty if never written to.
    logmnoc: VVec<u8>,
    /// Root task log buffer, empty if never written to.
    logroot: VVec<u8>,
    /// RM state monitor task log buffer, empty if never written to.
    logrmon: VVec<u8>,
}

impl RetainedLogBuffers {
    /// Returns `true` if the GSP never wrote to any of the buffers.
    fn is_empty(&self) -> bool {
        let Self {
            name: _,
            loginit,
            logintr,
            logrm,
            logmnoc,
            logroot,
            logrmon,
        } = self;

        loginit.is_empty()
            && logintr.is_empty()
            && logrm.is_empty()
            && logmnoc.is_empty()
            && logroot.is_empty()
            && logrmon.is_empty()
    }
}

/// Copies of the log buffers of all GPUs that are no longer bound.
pub(crate) struct RetainedLogs(KVec<Pin<KBox<debugfs::Scope<RetainedLogBuffers>>>>);

impl RetainedLogs {
    pub(crate) const fn new() -> Self {
        Self(KVec::new())
    }

    /// Drops the copies of the device named `name`, if any.
    fn remove(&mut self, name: &CStr) {
        self.0.retain(|gpu| *gpu.name != *name);
    }

    /// Adds the copies of a device.
    fn push(&mut self, gpu: Pin<KBox<debugfs::Scope<RetainedLogBuffers>>>) -> Result {
        self.0.push(gpu, GFP_KERNEL)?;
        Ok(())
    }
}
