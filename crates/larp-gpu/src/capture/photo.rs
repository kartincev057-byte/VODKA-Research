//! Single on-demand Photo Studio readback, independent of diagnostic captures.

use std::{
    cell::Cell,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use windows::Win32::{
    Foundation::HWND,
    Graphics::{Direct3D12::*, Dxgi::Common::*},
    UI::WindowsAndMessaging::GetWindowThreadProcessId,
};
use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

const DEADLINE: Duration = Duration::from_secs(3);
const FRAME_WAIT: Duration = Duration::from_secs(1);
const MAX_PIXELS: u64 = 7680 * 4320;
const PNG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

static ENABLED: OnceLock<bool> = OnceLock::new();
static STOPPED: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
static PENDING: AtomicBool = AtomicBool::new(false);
static PRESENTER: AtomicU32 = AtomicU32::new(0);
static WINDOW: AtomicU32 = AtomicU32::new(0);
static REQUEST: Mutex<Option<Request>> = Mutex::new(None);
// Only the serialized presenter updates this fence. Even after an API timeout,
// a second photo cannot allocate another readback while this flight is on the GPU.
static FLIGHT: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum PhotoError {
    Unsupported,
    Busy,
    Timeout,
    Stopping,
    Device,
    Output,
}

pub(crate) struct Request {
    sent: Instant,
    caller: u32,
    reply: SyncSender<Result<Readback, PhotoError>>,
}

pub(crate) struct Readback {
    pub device: ID3D12Device,
    pub buffer: ID3D12Resource,
    pub footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    pub submission: u64,
    pub bgra: bool,
}

thread_local! {
    static TITLE_PRESENTER: Cell<bool> = const { Cell::new(false) };
}

/// Mark entry before any callbacks on the title's presentation thread.
pub(crate) fn enter_present() {
    if enabled() {
        TITLE_PRESENTER.set(true);
    }
}

struct Busy;
impl Drop for Busy {
    fn drop(&mut self) {
        let mut slot = REQUEST.lock().unwrap_or_else(|e| e.into_inner());
        *slot = None;
        PENDING.store(false, Ordering::Release);
        BUSY.store(false, Ordering::Release);
    }
}

fn enabled() -> bool {
    *ENABLED.get_or_init(|| std::env::var_os("LARP_PHOTO_STUDIO").is_some_and(|s| s == "1"))
}

pub fn stop() {
    STOPPED.store(true, Ordering::Release);
    let slot = REQUEST.lock().unwrap_or_else(|e| e.into_inner()).take();
    PENDING.store(false, Ordering::Release);
    if let Some(request) = slot {
        let _ = request.reply.try_send(Err(PhotoError::Stopping));
    }
}

pub fn take() -> Result<String, PhotoError> {
    let caller = crate::host::thread_id();
    let presenter = PRESENTER.load(Ordering::Acquire);
    let window = WINDOW.load(Ordering::Acquire);
    tracing::info!(
        caller,
        presenter,
        window,
        "photo studio: screenshot requested"
    );
    if !enabled() || presenter == 0 || window == 0 {
        return Err(PhotoError::Unsupported);
    }
    if TITLE_PRESENTER.get() || caller == presenter || caller == window {
        return Err(PhotoError::Busy);
    }
    if BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(PhotoError::Busy);
    }
    let busy = Busy;
    let sent = Instant::now();
    let deadline = sent + DEADLINE;
    let (reply, scene) = mpsc::sync_channel(1);
    let (send, receive) = mpsc::sync_channel(1);
    {
        let mut slot = REQUEST.lock().unwrap_or_else(|e| e.into_inner());
        if STOPPED.load(Ordering::Acquire) {
            return Err(PhotoError::Stopping);
        }
        *slot = Some(Request {
            sent,
            caller,
            reply,
        });
        PENDING.store(true, Ordering::Release);
    }
    std::thread::Builder::new()
        .name("photo studio".into())
        .spawn(move || {
            let result = (|| {
                let frame = scene
                    .recv_timeout((sent + FRAME_WAIT).saturating_duration_since(Instant::now()))
                    .map_err(channel_error)??;
                write_photo(frame, deadline)
            })();
            drop(busy);
            let _ = send.try_send(result);
        })
        .map_err(|e| {
            tracing::warn!(%e, "photo studio: could not start worker");
            PhotoError::Output
        })?;
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(channel_error)?
}

fn channel_error(e: RecvTimeoutError) -> PhotoError {
    match e {
        RecvTimeoutError::Timeout => PhotoError::Timeout,
        RecvTimeoutError::Disconnected if STOPPED.load(Ordering::Acquire) => PhotoError::Stopping,
        RecvTimeoutError::Disconnected => PhotoError::Device,
    }
}

/// Called on the title presenter before composition or frame generation.
pub(crate) fn present(hwnd: HWND, frame: u64, read: impl FnOnce() -> Result<Readback, PhotoError>) {
    if !enabled() {
        return;
    }
    let current = crate::host::thread_id();
    if PRESENTER.load(Ordering::Relaxed) != current || WINDOW.load(Ordering::Relaxed) == 0 {
        // SAFETY: querying Win32 with the presenter's HWND.
        let window = unsafe { GetWindowThreadProcessId(hwnd, None) };
        WINDOW.store(window, Ordering::Release);
        PRESENTER.store(current, Ordering::Release);
    }
    if !PENDING.load(Ordering::Acquire) {
        return;
    }
    let request = {
        let mut slot = REQUEST.lock().unwrap_or_else(|e| e.into_inner());
        PENDING.store(false, Ordering::Release);
        slot.take()
    };
    if let Some(request) = request {
        let waited = request.sent.elapsed();
        tracing::info!(
            frame,
            caller = request.caller,
            presenter = current,
            ?waited,
            "photo studio: scene selected"
        );
        let result = if STOPPED.load(Ordering::Acquire) {
            Err(PhotoError::Stopping)
        } else if waited >= FRAME_WAIT {
            Err(PhotoError::Timeout)
        } else if request.caller == current
            || FLIGHT.load(Ordering::Acquire) > crate::host::finished()
        {
            Err(PhotoError::Busy)
        } else {
            read().inspect(|readback| FLIGHT.store(readback.submission, Ordering::Release))
        };
        let _ = request.reply.try_send(result);
    }
}

pub(crate) fn format(desc: &D3D12_RESOURCE_DESC, output: DXGI_FORMAT) -> Result<bool, PhotoError> {
    if desc.Width == 0
        || desc.Height == 0
        || desc.Width.saturating_mul(u64::from(desc.Height)) > MAX_PIXELS
        || desc.SampleDesc.Count != 1
        || !matches!(
            output,
            DXGI_FORMAT_R8G8B8A8_UNORM
                | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
                | DXGI_FORMAT_B8G8R8A8_UNORM
                | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        )
    {
        return Err(PhotoError::Unsupported);
    }
    match desc.Format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => Ok(false),
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => Ok(true),
        _ => Err(PhotoError::Unsupported),
    }
}

fn check_deadline(deadline: Instant) -> Result<(), PhotoError> {
    if STOPPED.load(Ordering::Acquire) {
        Err(PhotoError::Stopping)
    } else if Instant::now() >= deadline {
        Err(PhotoError::Timeout)
    } else {
        Ok(())
    }
}

fn write_photo(frame: Readback, deadline: Instant) -> Result<String, PhotoError> {
    loop {
        check_deadline(deadline)?;
        // SAFETY: a live D3D12 device. Removal can also advance fences.
        unsafe { frame.device.GetDeviceRemovedReason() }.map_err(|_| PhotoError::Device)?;
        if crate::host::finished() >= frame.submission {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let Readback {
        device,
        buffer,
        footprint,
        bgra,
        ..
    } = frame;
    let f = footprint.Footprint;
    let raw = map_completed(&buffer, footprint, bgra)?;
    // SAFETY: this is still the device that owns the readback.
    unsafe { device.GetDeviceRemovedReason() }.map_err(|_| PhotoError::Device)?;
    drop(buffer);
    check_deadline(deadline)?;
    let png = encode(f.Width, f.Height, &raw)?;
    let dir = photo_dir().map_err(|e| {
        tracing::warn!(%e, "photo studio: invalid destination");
        PhotoError::Output
    })?;
    let id = local_id();
    save(&dir, &id, &png, || check_deadline(deadline)).inspect_err(|e| {
        tracing::warn!(path = %dir.display(), ?e, "photo studio: output failed");
    })?;
    tracing::info!(path = %dir.join(format!("{id}.png")).display(), width = f.Width, height = f.Height,
        "photo studio: PNG committed");
    Ok(id)
}

/// The caller must observe completion of the copy before calling this.
fn map_completed(
    buffer: &ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    bgra: bool,
) -> Result<Vec<u8>, PhotoError> {
    let f = footprint.Footprint;
    let pitch = f.RowPitch as usize;
    let len = row_extent(f.Width, f.Height, pitch).ok_or(PhotoError::Device)?;
    let offset = usize::try_from(footprint.Offset).map_err(|_| PhotoError::Device)?;
    let end = offset.checked_add(len).ok_or(PhotoError::Device)?;
    // SAFETY: the live readback's allocation is known after its copy fence.
    if end as u64 > unsafe { buffer.GetDesc() }.Width {
        return Err(PhotoError::Device);
    }
    let mut mapped = std::ptr::null_mut();
    let range = D3D12_RANGE {
        Begin: offset,
        End: end,
    };
    // SAFETY: a live buffer on a readback heap with a completed GPU copy.
    unsafe { buffer.Map(0, Some(&range), Some(&mut mapped)) }.map_err(|_| PhotoError::Device)?;
    let raw = if mapped.is_null() {
        Err(PhotoError::Device)
    } else {
        // SAFETY: the mapped resource contains the entire checked range.
        let bytes = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>().add(offset), len) };
        rgb_rows(f.Width, f.Height, pitch, bgra, bytes).ok_or(PhotoError::Device)
    };
    // SAFETY: balances Map; the CPU did not modify the resource.
    unsafe { buffer.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
    raw
}

fn row_extent(width: u32, height: u32, pitch: usize) -> Option<usize> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return None;
    }
    let row = width as usize * 4;
    if row > pitch {
        return None;
    }
    (height as usize - 1).checked_mul(pitch)?.checked_add(row)
}

fn rgb_rows(width: u32, height: u32, pitch: usize, bgra: bool, bytes: &[u8]) -> Option<Vec<u8>> {
    if row_extent(width, height, pitch)? > bytes.len() {
        return None;
    }
    let width = width as usize;
    let mut rgb = Vec::with_capacity((width * 3 + 1) * height as usize);
    for row in bytes.chunks(pitch).take(height as usize) {
        rgb.push(0); // PNG filter None
        for p in row[..width * 4].chunks_exact(4) {
            rgb.extend_from_slice(&[
                p[if bgra { 2 } else { 0 }],
                p[1],
                p[if bgra { 0 } else { 2 }],
            ]);
        }
    }
    Some(rgb)
}

fn encode(width: u32, height: u32, rows: &[u8]) -> Result<Vec<u8>, PhotoError> {
    let mut compressed = vec![0; zlib_rs::compress_bound(rows.len())];
    let (idat, code) =
        zlib_rs::compress_slice(&mut compressed, rows, zlib_rs::DeflateConfig::new(3));
    if code != zlib_rs::ReturnCode::Ok {
        return Err(PhotoError::Output);
    }
    let mut png = Vec::with_capacity(idat.len() + 70);
    png.extend(PNG);
    let mut header = [0; 13];
    header[..4].copy_from_slice(&width.to_be_bytes());
    header[4..8].copy_from_slice(&height.to_be_bytes());
    header[8..].copy_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    super::chunk(&mut png, b"IHDR", &header);
    super::chunk(&mut png, b"sRGB", &[0]);
    super::chunk(&mut png, b"IDAT", idat);
    super::chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn photo_dir() -> anyhow::Result<PathBuf> {
    let dir = match std::env::var_os("LARP_PHOTOS_DIR").filter(|p| !p.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => larp_core::Config::load()?.data_dir.join("photos"),
    };
    anyhow::ensure!(dir.is_absolute(), "the photo directory must be absolute");
    larp_core::ensure_outside_repo(&dir)?;
    fs::create_dir_all(&dir)?;
    let dir = dir.canonicalize()?;
    larp_core::ensure_outside_repo(&dir)?;
    Ok(dir)
}

fn local_id() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "photo-{stamp}-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn save(
    dir: &Path,
    id: &str,
    png: &[u8],
    allow_commit: impl FnOnce() -> Result<(), PhotoError>,
) -> Result<(), PhotoError> {
    let temp_path = dir.join(format!(".{id}.tmp"));
    let path = dir.join(format!("{id}.png"));
    let output = |e: io::Error| {
        tracing::warn!(%e, path = %path.display(), "photo studio: file operation failed");
        PhotoError::Output
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(output)?;
    let temp = Temp(temp_path);
    // Keep ownership of the temp-file guard until the file handle is closed, including on failure.
    let written = file.write_all(png).and_then(|()| file.sync_all());
    drop(file);
    written.map_err(output)?;
    allow_commit()?;
    commit(&temp.0, &path).map_err(output)?;
    let mut signature = [0; 8];
    let mut file = File::open(&path).map_err(output)?;
    file.read_exact(&mut signature).map_err(output)?;
    if &signature != PNG || file.metadata().map_err(output)?.len() != png.len() as u64 {
        return Err(PhotoError::Output);
    }
    Ok(())
}

fn commit(from: &Path, to: &Path) -> io::Result<()> {
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let name: Vec<_> = path.as_os_str().encode_wide().collect();
        if name.contains(&0) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        Ok(name.into_iter().chain([0]).collect())
    }
    let from = wide(from)?;
    let to = wide(to)?;
    // SAFETY: two live, terminated UTF-16 paths. Rename in the same directory
    // with no replace or copy permission; a collision leaves the old file alone.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_bgra_and_rgba_encode_the_full_image() {
        let pixels = [
            1, 2, 3, 255, 4, 5, 6, 255, 99, 99, 99, 99, 7, 8, 9, 255, 10, 11, 12, 0,
        ];
        let raw = rgb_rows(2, 2, 12, true, &pixels).unwrap();
        assert_eq!(raw, [0, 3, 2, 1, 6, 5, 4, 0, 9, 8, 7, 12, 11, 10]);
        assert_eq!(
            &rgb_rows(2, 2, 12, false, &pixels).unwrap()[..7],
            &[0, 1, 2, 3, 4, 5, 6]
        );
        assert!(rgb_rows(2, 2, 12, true, &pixels[..19]).is_none());
        let png = encode(2, 2, &raw).unwrap();
        assert_eq!(&png[..8], PNG);
        assert_eq!(&png[16..24], &[0, 0, 0, 2, 0, 0, 0, 2]);
        let idat_len = u32::from_be_bytes(png[46..50].try_into().unwrap()) as usize;
        assert_eq!(&png[50..54], b"IDAT");
        let mut output = [0; 14];
        let (actual, rc) = zlib_rs::decompress_slice(
            &mut output,
            &png[54..54 + idat_len],
            zlib_rs::InflateConfig::default(),
        );
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        assert_eq!(actual, raw);
    }

    #[test]
    fn commit_is_readable_cancellable_and_never_replaces_an_existing_photo() {
        let path = std::env::temp_dir().join(local_id());
        fs::create_dir(&path).unwrap();
        let png = encode(1, 1, &[0, 1, 2, 3]).unwrap();
        assert!(matches!(
            save(&path, "one", &png, || Err(PhotoError::Timeout)),
            Err(PhotoError::Timeout)
        ));
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
        save(&path, "one", &png, || Ok(())).unwrap();
        assert!(save(&path, "one", &png, || Ok(())).is_err());
        assert_eq!(fs::read(path.join("one.png")).unwrap(), png);
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        assert!(save(&path.join("one.png"), "two", &png, || Ok(())).is_err());
        assert_ne!(local_id(), local_id());
        fs::remove_dir_all(path).unwrap();
    }
}

#[cfg(test)]
mod warp {
    use super::*;
    use windows::Win32::Graphics::{
        Direct3D::D3D_FEATURE_LEVEL_11_0,
        Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4},
    };
    use windows::core::Interface;

    #[test]
    fn rgba_scene_copy_and_mapping_agree_on_warp() {
        // SAFETY: the texture, descriptor, allocator and list live until
        // their fence completes. The CPU maps the readback only afterward.
        unsafe {
            let Ok(adapter) = CreateDXGIFactory1::<IDXGIFactory4>()
                .and_then(|f| f.EnumWarpAdapter::<IDXGIAdapter>())
            else {
                eprintln!("no WARP adapter: skipped");
                return;
            };
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).is_err() {
                eprintln!("no D3D12 WARP device: skipped");
                return;
            }
            let device = device.unwrap();
            let kind = D3D12_COMMAND_LIST_TYPE_DIRECT;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: kind,
                    ..Default::default()
                })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(kind).unwrap();
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, kind, &allocator, None).unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let views: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap();
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 3,
                Height: 2,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            let mut texture: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    None,
                    &mut texture,
                )
                .unwrap();
            let texture = texture.unwrap();
            let rtv = views.GetCPUDescriptorHandleForHeapStart();
            device.CreateRenderTargetView(&texture, None, rtv);
            list.ClearRenderTargetView(rtv, &[1.0, 0.0, 0.0, 1.0], None);
            list.ResourceBarrier(&[crate::host::transition(
                &texture,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let (buffer, footprint) = super::super::read_back(&device, &list, &texture).unwrap();
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            queue.Signal(&fence, 1).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while fence.GetCompletedValue() < 1 {
                assert!(Instant::now() < deadline, "WARP copy did not complete");
                std::thread::sleep(Duration::from_millis(1));
            }
            device.GetDeviceRemovedReason().unwrap();
            assert!(footprint.Footprint.RowPitch > 12);
            let rgb = map_completed(&buffer, footprint, false).unwrap();
            let row = [0, 255, 0, 0, 255, 0, 0, 255, 0, 0];
            assert_eq!(rgb, [row, row].concat());
        }
    }
}
