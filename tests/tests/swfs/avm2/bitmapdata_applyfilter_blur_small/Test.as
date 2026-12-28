package {
import flash.display.BitmapData;
import flash.display.Sprite;
import flash.filters.BlurFilter;
import flash.geom.Point;

[SWF(width="100", height="100")]
public class Test extends Sprite {
    private var seed: uint = 1;

    private function random(): uint {
        seed = (seed * 1103515 + 12345) & 0x7fffffff;
        return seed >>> 8;
    }

    private function noise(width: int, height: int, transparent: Boolean): BitmapData {
        var bitmap: BitmapData = new BitmapData(width, height, transparent, 0);
        for (var y: int = 0; y < height; y++) {
            for (var x: int = 0; x < width; x++) {
                bitmap.setPixel32(x, y, (random() & 0xffff) << 16 | (random() & 0xffff));
            }
        }
        return bitmap;
    }

    private function checksum(bitmap: BitmapData): String {
        var a: uint = 1;
        var b: uint = 0;
        for (var y: int = 0; y < bitmap.height; y++) {
            for (var x: int = 0; x < bitmap.width; x++) {
                var pixel: uint = bitmap.getPixel32(x, y);
                for (var i: int = 0; i < 32; i += 8) {
                    a = (a + (pixel >>> i & 0xff)) % 65521;
                    b = (b + a) % 65521;
                }
            }
        }
        return (b * 65536 + a).toString(16);
    }

    public function Test() {
        var blurs: Array = [
            [4, 4, 0], [0.5, 4, 1], [1.05, 1.0625, 1], [2.3, 1, 1], [4, 4, 2], [4.5, 4.5, 3],
            [6, 2, 2], [7.25, 9.9, 3], [12, 5, 1], [25.7, 33.3, 2], [130.6, 1, 2], [255, 255, 15]
        ];
        for each (var size: Array in [[16, 16], [13, 5], [1, 7], [600, 5]]) {
            var source: BitmapData = noise(size[0], size[1], size[0] != 16);
            trace("// " + size + ": " + checksum(source));
            for each (var blur: Array in blurs) {
                // Flash treats a single pass that's wider than the bitmap differently.
                if (blur[2] != 1 || blur[0] <= size[0] && blur[1] <= size[1]) {
                    var bitmap: BitmapData = source.clone();
                    bitmap.applyFilter(bitmap, bitmap.rect, new Point(), new BlurFilter(blur[0], blur[1], blur[2]));
                    trace(blur + ": " + checksum(bitmap));
                }
            }
        }
    }
}
}
