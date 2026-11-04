use exs2sfz::audio::decode::{decode_file, DecodeOptions};
fn main() {
    for p in std::env::args().skip(1) {
        match decode_file(&p, DecodeOptions { threads: 1 }) {
            Ok(a) => println!("OK {} {}Hz {}ch {}bit {}frames", p, a.rate, a.channels, a.bits, a.frames),
            Err(e) => println!("FAIL {p}: {e:#}"),
        }
    }
}
