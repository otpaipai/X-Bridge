//! Binary fixture pipeline, no filesystem access. One image on stdin.
use std::io::{Read, Write};
use xb_image_codec::{decode, encode};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().ok_or("mode")?;
    let w = args.next().ok_or("width")?.parse()?;
    let h = args.next().ok_or("height")?.parse()?;
    let mut data = Vec::new();
    std::io::stdin()
        .take(36 * 1024 * 1024 + 1)
        .read_to_end(&mut data)?;
    let result = match mode.as_str() {
        "encode" => encode(w, h, &data)?.ok_or("not smaller")?,
        "decode" => decode(w, h, &data)?,
        _ => return Err("expected encode or decode".into()),
    };
    std::io::stdout().write_all(&result)?;
    Ok(())
}
