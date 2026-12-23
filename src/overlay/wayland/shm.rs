//! Both buffers share a private memfd. The compositor owns an attached slot
//! until wl_buffer.release, independently of the frame callback.
use super::{Rect, ResultOf, backend, display::State};
use std::{
    fs::File,
    os::{
        fd::{AsFd, FromRawFd},
        unix::fs::FileExt,
    },
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tiny_skia::{IntRect, Pixmap};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_shm::{Format, WlShm},
        wl_shm_pool::WlShmPool,
    },
};

pub(super) struct Buffers {
    file: File,
    slots: [Slot; 2],
    pixels: Vec<u8>,
    pub size: (u32, u32),
}

struct Slot {
    buffer: WlBuffer,
    released: Arc<AtomicBool>,
    dirty: Vec<IntRect>,
}

pub(super) struct Upload<'a> {
    pub buffer: &'a WlBuffer,
    pub damage: std::vec::Drain<'a, IntRect>,
}

impl Buffers {
    pub fn new(shm: &WlShm, qh: &QueueHandle<State>, size: (u32, u32)) -> ResultOf<Self> {
        let (width, height) = size;
        let bytes = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(8))
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| backend("surface too large for wl_shm"))?;
        // SAFETY: a valid nul-terminated name is passed, and a non-negative
        // result is a fresh descriptor owned exclusively by this File.
        let fd = unsafe { libc::memfd_create(c"deskdive-hud".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(backend(std::io::Error::last_os_error()));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(bytes as u64).map_err(backend)?;
        let pool = shm.create_pool(file.as_fd(), bytes, qh, ());
        let slots = [0, bytes / 2].map(|offset| {
            let released = Arc::new(AtomicBool::new(true));
            let buffer = pool.create_buffer(
                offset,
                width as i32,
                height as i32,
                (width * 4) as i32,
                Format::Argb8888,
                qh,
                released.clone(),
            );
            Slot {
                buffer,
                released,
                dirty: Vec::new(),
            }
        });
        pool.destroy();
        Ok(Self {
            file,
            slots,
            pixels: Vec::new(),
            size,
        })
    }

    /// Damage is local to the workspace pixmap; each slot tracks the subset
    /// that intersects this output, relative to the start of its own buffer.
    pub fn paint(&mut self, image: &Pixmap, source: IntRect, damage: Option<&[Rect]>) -> bool {
        if !self.pixels.is_empty()
            && let Some(rects) = damage
        {
            let mut changed = false;
            for r in rects {
                if let Some(patch) = IntRect::from_xywh(r.x, r.y, r.width, r.height)
                    .and_then(|r| r.intersect(&source))
                {
                    self.stage(image, source, patch);
                    changed = true;
                }
            }
            return changed;
        }
        self.pixels
            .resize((self.size.0 * self.size.1 * 4) as usize, 0);
        self.stage(image, source, source);
        true
    }

    fn stage(&mut self, image: &Pixmap, source: IntRect, patch: IntRect) {
        let local = patch.translate(-source.x(), -source.y()).unwrap();
        let pitch = image.width() as usize * 4;
        let stride = self.size.0 as usize * 4;
        let row = patch.width() as usize * 4;
        for y in 0..patch.height() as usize {
            let start = (patch.y() as usize + y) * pitch + patch.x() as usize * 4;
            let src = &image.data()[start..start + row];
            let offset = (local.y() as usize + y) * stride + local.x() as usize * 4;
            let dst = &mut self.pixels[offset..offset + row];
            // tiny-skia and wl_shm both use premultiplied alpha.
            for ([r, g, b, a], pixel) in src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0)
            {
                *pixel = u32::from_be_bytes([*a, *r, *g, *b]).to_ne_bytes();
            }
        }
        self.mark(local);
    }

    pub fn invalidate(&mut self) {
        self.mark(IntRect::from_xywh(0, 0, self.size.0, self.size.1).unwrap());
    }

    fn mark(&mut self, rect: IntRect) {
        for slot in &mut self.slots {
            let dirty = &mut slot.dirty;
            if dirty.iter().any(|r| r.contains(&rect)) {
                continue;
            }
            dirty.retain(|r| !rect.contains(r));
            // A compositor can hold one slot indefinitely while the other
            // keeps cycling. Bound the history of that slot only.
            const MAX_DIRTY_RECTS: usize = 128; // Two 64-sample motion trails.
            if dirty.len() >= MAX_DIRTY_RECTS {
                dirty.clear();
                dirty.push(IntRect::from_xywh(0, 0, self.size.0, self.size.1).unwrap());
            } else {
                dirty.push(rect);
            }
        }
    }

    pub fn acquire(&mut self) -> ResultOf<Option<Upload<'_>>> {
        let Some((index, slot)) = self
            .slots
            .iter_mut()
            .enumerate()
            .find(|(_, s)| s.released.load(Ordering::Relaxed))
        else {
            return Ok(None);
        };
        let base = index * self.pixels.len();
        let stride = self.size.0 as usize * 4;
        for r in &slot.dirty {
            let start = r.y() as usize * stride + r.x() as usize * 4;
            let (rows, len) = if r.width() == self.size.0 {
                (1, r.height() as usize * stride)
            } else {
                (r.height() as usize, r.width() as usize * 4)
            };
            for y in 0..rows {
                let offset = start + y * stride;
                self.file
                    .write_all_at(&self.pixels[offset..offset + len], (base + offset) as u64)
                    .map_err(backend)?;
            }
        }
        slot.released.store(false, Ordering::Relaxed);
        Ok(Some(Upload {
            buffer: &slot.buffer,
            damage: slot.dirty.drain(..),
        }))
    }
}

impl Drop for Buffers {
    fn drop(&mut self) {
        for slot in &self.slots {
            slot.buffer.destroy();
        }
    }
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);

impl Dispatch<WlBuffer, Arc<AtomicBool>> for State {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: wl_buffer::Event,
        released: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        released.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn alternating_slots_catch_up_without_stale_pixels() -> ResultOf<()> {
        let (client, _server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        let shm = conn.display().get_registry(&qh, ()).bind(1, 1, &qh, ());
        let mut buffers = Buffers::new(&shm, &qh, (4, 3))?;
        let read = |buffers: &Buffers, index: u64| {
            let mut bytes = [0; 48];
            buffers.file.read_exact_at(&mut bytes, index * 48).unwrap();
            std::array::from_fn::<_, 12, _>(|i| u32::from_ne_bytes(bytes.as_chunks::<4>().0[i]))
        };
        let mut image = Pixmap::new(6, 4).unwrap();
        let source = IntRect::from_xywh(1, 1, 4, 3).unwrap();
        let full = IntRect::from_xywh(0, 0, 4, 3).unwrap();
        let left = Rect {
            x: 0,
            y: 1,
            width: 2,
            height: 1,
        };
        let right = Rect {
            x: 4,
            y: 2,
            width: 2,
            height: 2,
        };
        let middle = Rect {
            x: 2,
            y: 2,
            width: 1,
            height: 1,
        };
        let clear = |image: &mut Pixmap, x: usize, y: usize| {
            image.pixels_mut()[y * 6 + x] = tiny_skia::PremultipliedColorU8::TRANSPARENT;
        };
        image.fill(tiny_skia::Color::from_rgba8(1, 2, 3, 255));
        buffers.paint(&image, source, Some(&[left]));
        assert_eq!(buffers.acquire()?.unwrap().damage.as_slice(), [full]);
        let mut expected = [0xff010203; 12];
        assert_eq!(read(&buffers, 0), expected);

        clear(&mut image, 1, 1);
        buffers.paint(&image, source, Some(&[left]));
        assert_eq!(buffers.acquire()?.unwrap().damage.as_slice(), [full]);
        expected[0] = 0;
        assert_eq!(read(&buffers, 1), expected);

        // Both slots are held. Stage two more updates before either release.
        clear(&mut image, 4, 2);
        clear(&mut image, 4, 3);
        buffers.paint(&image, source, Some(&[right]));
        clear(&mut image, 2, 2);
        buffers.paint(&image, source, Some(&[middle]));
        assert!(buffers.acquire()?.is_none());
        assert_eq!(read(&buffers, 0), [0xff010203; 12]);
        assert_eq!(read(&buffers, 1), expected);

        buffers.slots[0].released.store(true, Ordering::Relaxed);
        // A sentinel outside the first patch checks that even a damaged
        // row is written only over the affected columns.
        buffers.file.write_all_at(&[0xaa; 4], 8).unwrap();
        let changed: Vec<_> = buffers.acquire()?.unwrap().damage.collect();
        expected[7] = 0;
        expected[11] = 0;
        expected[5] = 0;
        let mut partial = expected;
        partial[2] = 0xaaaaaaaa;
        assert_eq!(read(&buffers, 0), partial);
        assert_eq!(
            changed,
            [
                IntRect::from_xywh(0, 0, 1, 1).unwrap(),
                IntRect::from_xywh(3, 1, 1, 2).unwrap(),
                IntRect::from_xywh(1, 1, 1, 1).unwrap(),
            ]
        );

        image.pixels_mut()[7] =
            tiny_skia::PremultipliedColorU8::from_rgba(80, 40, 20, 128).unwrap();
        buffers.paint(&image, source, Some(&[left]));
        buffers.slots[1].released.store(true, Ordering::Relaxed);
        assert_eq!(buffers.acquire()?.unwrap().damage.len(), 3);
        expected[0] = 0x80502814;
        assert_eq!(read(&buffers, 1), expected);

        assert!(!buffers.paint(&image, source, Some(&[Rect { x: 5, ..middle }])));
        buffers.invalidate();
        for index in 0..2 {
            buffers.slots[index].released.store(true, Ordering::Relaxed);
            assert_eq!(buffers.acquire()?.unwrap().damage.as_slice(), [full]);
            assert_eq!(read(&buffers, index as u64), expected);
        }
        Ok(())
    }
}
