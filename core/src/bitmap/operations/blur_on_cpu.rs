use crate::bitmap::bitmap_data::{BitmapData, Color};
use gc_arena::Mutation;
use ruffle_render::backend::RenderBackend;
use ruffle_render::bitmap::PixelRegion;
use swf::{BlurFilter, Fixed16};

/// Bitmaps with more pixels than this are left to the GPU.
const MAX_PIXELS: u32 = 128 * 128;

/// Blurs a whole small bitmap in place, matching Flash's output exactly.
/// This avoids a slow GPU readback if the pixels are used on the CPU afterwards.
///
/// Returns false if the blur should be done on the GPU instead.
pub fn blur_on_cpu<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    filter: &BlurFilter,
) -> bool {
    let (width, height) = (target.width(), target.height());
    let region = PixelRegion::for_whole_size(width, height);
    let passes = filter.num_passes();
    let [blur_x, blur_y] = [filter.blur_x, filter.blur_y].map(|b| b.min(Fixed16::from_f32(255.0)));

    // Flash treats a single pass that's wider than the bitmap differently.
    let fits = |blur: Fixed16, len| passes != 1 || blur.to_f64() <= f64::from(len);
    if width * height > MAX_PIXELS
        || !target.can_read(region)
        || !fits(blur_x, width)
        || !fits(blur_y, height)
    {
        return false;
    }

    let mut write = target.sync(renderer).borrow_mut(mc);
    let pixels = write.raw_pixels_mut();
    let (w, h) = (width as usize, height as usize);
    for _ in 0..passes {
        for y in 0..h {
            blur_line(pixels, y * w, 1, w, blur_x);
        }
    }
    for _ in 0..passes {
        for x in 0..w {
            blur_line(pixels, x, w, h, blur_y);
        }
    }
    write.set_cpu_dirty(mc, region);
    true
}

/// Applies a box blur to one row or column.
fn blur_line(pixels: &mut [Color], start: usize, stride: usize, len: usize, size: Fixed16) {
    let line: Vec<_> = (0..len)
        .map(|i| pixels[start + i * stride])
        .map(|c| [c.red(), c.green(), c.blue(), c.alpha()].map(i32::from))
        .collect();
    let get = |i: i32| line[i.clamp(0, len as i32 - 1) as usize];

    // The blur is never wider than half of the bitmap. Flash stores the radius
    // in 1/64ths, with less precision for wider blurs.
    let size = size.get().min((len as i32) << 15).max(1 << 16);
    let radius = (size - (1 << 16)) >> 11 & (-1 << (size >> 16).ilog2());
    // The outermost pixels on both sides are weighted by `edge` 1/64ths.
    let (inner, edge) = (radius / 64, radius % 64);

    let mut sum = [0; 4];
    for color in (-inner..=inner).map(get) {
        sum = std::array::from_fn(|c| sum[c] + color[c]);
    }
    for i in 0..len as i32 {
        let (left, first, right) = (get(i - inner - 1), get(i - inner), get(i + inner + 1));
        let [r, g, b, a] = std::array::from_fn(|c| {
            ((sum[c] * 64 + (left[c] + right[c]) * edge) / (64 + radius * 2)) as u8
        });
        pixels[start + i as usize * stride] = Color::rgba(r, g, b, a);
        sum = std::array::from_fn(|c| sum[c] + right[c] - first[c]);
    }
}
