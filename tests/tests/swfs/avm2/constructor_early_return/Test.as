package {
	import flash.display.Sprite;

	public class Test extends Sprite {
		public function Test() {
			var last:String = "";
			for (var i:int = 0; i < 200; i++) {
				var limit:Limit = make(i);
				var now:String = limit == null ? "null" : (limit.value < 100 ? "small" : "large");
				if (now != last) {
					trace(i, now);
					last = now;
				}
			}
		}

		private function make(i:int):Limit {
			return new Limit(i);
		}
	}
}

class Limit {
	public var value:int;

	public function Limit(value:int) {
		if (value > 100) {
			this.value = 100;
			return;
		}
		this.value = value;
	}
}
