//! Optional, bounded measurements for a single viewer. File I/O stays out of
//! the two hot paths. A GDI return is not a physical display timestamp.
use crate::live::FrameTiming;
use anyhow::Result;
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
    sync::Mutex,
    time::Instant,
};

const MAX_RECORDS: usize = 65536;

#[derive(Clone, Copy)]
pub enum Presenter {
    Gdi,
    D3d11,
}

enum Event {
    Frame(FrameTiming),
    Draw {
        frame: u64,
        begin: Instant,
        end: Instant,
        drawn: bool,
        source_pixels: u32,
        presenter: Presenter,
    },
}

struct Samples {
    events: Vec<Event>,
    skipped: u64,
}

pub struct Log {
    origin: Instant,
    file: File,
    max_records: usize,
    samples: Mutex<Samples>,
}

impl Log {
    pub fn create(path: PathBuf) -> Result<Self> {
        Self::with_limit(path, MAX_RECORDS)
    }

    fn with_limit(path: PathBuf, max_records: usize) -> Result<Self> {
        Ok(Self {
            file: File::create_new(path)?,
            origin: Instant::now(),
            max_records,
            samples: Mutex::new(Samples {
                events: Vec::new(),
                skipped: 0,
            }),
        })
    }

    fn record(&self, event: Event) {
        let mut s = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        if s.events.len() < self.max_records {
            s.events.push(event);
        } else {
            s.skipped += 1;
        }
    }

    pub fn frame(&self, view: &mut crate::live::View) {
        if let Some(timing) = view.timing.take() {
            self.record(Event::Frame(timing));
        }
    }

    pub fn draw(
        &self,
        frame: u64,
        begin: Instant,
        drawn: bool,
        source_pixels: u32,
        presenter: Presenter,
    ) {
        self.record(Event::Draw {
            frame,
            begin,
            end: Instant::now(),
            drawn,
            source_pixels,
            presenter,
        });
    }

    pub fn finish(&self) -> Result<()> {
        let mut out = BufWriter::new(&self.file);
        let at = |t: Instant| t.duration_since(self.origin).as_micros();
        let s = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        writeln!(
            out,
            "event,frame,bytes,begin_us,read_us,decoded_us,applied_us,end_us,source_pixels,presenter,decompress_us,xeda_us,body_us,xeda_tiles,lz4_parallel"
        )?;
        for event in &s.events {
            match event {
                Event::Frame(t) => writeln!(
                    out,
                    "frame,{},{},{},{},{},{},{},0,,{},{},{},{},{}",
                    t.frame,
                    t.bytes,
                    at(t.start),
                    at(t.received),
                    at(t.decoded),
                    at(t.applied),
                    at(t.acknowledged),
                    t.decompress_us,
                    t.xeda_us,
                    t.body_us,
                    t.xeda_tiles,
                    u8::from(t.lz4_parallel),
                )?,
                &Event::Draw {
                    frame,
                    begin,
                    end,
                    drawn,
                    source_pixels,
                    presenter,
                } => writeln!(
                    out,
                    "{},{frame},0,{},0,0,0,{},{source_pixels},{},0,0,0,0,0",
                    if drawn { "paint" } else { "clipped" },
                    at(begin),
                    at(end),
                    match presenter {
                        Presenter::Gdi => "gdi",
                        Presenter::D3d11 => "d3d11",
                    }
                )?,
            }
        }
        if s.skipped != 0 {
            writeln!(out, "overflow,0,{},0,0,0,0,0,0,,0,0,0,0,0", s.skipped)?;
        }
        out.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "xb-timing-{name}-{}-{nanos}.csv",
            std::process::id()
        ))
    }

    #[test]
    fn writes_header_frames_draws_and_overflow() {
        let path = temp_path("overflow");
        let log = Log::with_limit(path.clone(), 2).unwrap();
        let t0 = log.origin;
        log.record(Event::Frame(FrameTiming {
            frame: 7,
            bytes: 1234,
            start: t0 + Duration::from_micros(10),
            received: t0 + Duration::from_micros(20),
            decoded: t0 + Duration::from_micros(30),
            applied: t0 + Duration::from_micros(40),
            acknowledged: t0 + Duration::from_micros(50),
            decompress_us: 4,
            xeda_us: 3,
            body_us: 5,
            xeda_tiles: 12,
            lz4_parallel: true,
        }));
        log.draw(
            7,
            t0 + Duration::from_micros(60),
            true,
            2073600,
            Presenter::D3d11,
        );
        log.draw(
            8,
            t0 + Duration::from_micros(70),
            false,
            100,
            Presenter::Gdi,
        );
        log.finish().unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(
            lines[0],
            "event,frame,bytes,begin_us,read_us,decoded_us,applied_us,end_us,source_pixels,presenter,decompress_us,xeda_us,body_us,xeda_tiles,lz4_parallel"
        );
        assert_eq!(lines[1], "frame,7,1234,10,20,30,40,50,0,,4,3,5,12,1");
        assert!(
            lines[2].starts_with("paint,7,0,60,0,0,0,")
                && lines[2].ends_with(",2073600,d3d11,0,0,0,0,0")
        );
        assert_eq!(lines[3], "overflow,0,1,0,0,0,0,0,0,,0,0,0,0,0");
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn create_refuses_to_overwrite_existing_file() {
        let path = temp_path("exclusive");
        let _first = Log::create(path.clone()).unwrap();
        assert!(Log::create(path.clone()).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
