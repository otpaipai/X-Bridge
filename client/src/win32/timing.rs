//! Optional, bounded measurements for a single viewer. File I/O stays out of
//! the two hot paths. A GDI return is not a physical display timestamp.
use anyhow::Result;
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
    sync::Mutex,
    time::Instant,
};
use xb_client::live::FrameTiming;

const MAX_RECORDS: usize = 65536;

enum Event {
    Frame(FrameTiming),
    Draw {
        frame: u64,
        begin: Instant,
        end: Instant,
        drawn: bool,
        source_pixels: u32,
    },
}

struct Samples {
    events: Vec<Event>,
    skipped: u64,
}

pub struct Log {
    origin: Instant,
    file: File,
    samples: Mutex<Samples>,
}

impl Log {
    pub fn create(path: PathBuf) -> Result<Self> {
        Ok(Self {
            file: File::create_new(path)?,
            origin: Instant::now(),
            samples: Mutex::new(Samples {
                events: Vec::new(),
                skipped: 0,
            }),
        })
    }
    fn record(&self, event: Event) {
        if let Ok(mut s) = self.samples.lock() {
            if s.events.len() < MAX_RECORDS {
                s.events.push(event);
            } else {
                s.skipped += 1;
            }
        }
    }
    pub fn frame(&self, view: &mut xb_client::live::View) {
        if let Some(timing) = view.timing.take() {
            self.record(Event::Frame(timing));
        }
    }
    pub fn draw(&self, frame: u64, begin: Instant, drawn: bool, source_pixels: u32) {
        self.record(Event::Draw {
            frame,
            begin,
            end: Instant::now(),
            drawn,
            source_pixels,
        });
    }
    pub fn finish(&self) -> Result<()> {
        let mut out = BufWriter::new(&self.file);
        let at = |t: Instant| t.duration_since(self.origin).as_micros();
        let s = self.samples.lock().unwrap();
        writeln!(
            out,
            "event,frame,bytes,begin_us,read_us,decoded_us,applied_us,end_us,source_pixels"
        )?;
        for event in &s.events {
            match event {
                Event::Frame(t) => writeln!(
                    out,
                    "frame,{},{},{},{},{},{},{},0",
                    t.frame,
                    t.bytes,
                    at(t.start),
                    at(t.received),
                    at(t.decoded),
                    at(t.applied),
                    at(t.acknowledged)
                )?,
                &Event::Draw {
                    frame,
                    begin,
                    end,
                    drawn,
                    source_pixels,
                } => writeln!(
                    out,
                    "{},{frame},0,{},0,0,0,{},{source_pixels}",
                    if drawn { "paint" } else { "clipped" },
                    at(begin),
                    at(end)
                )?,
            }
        }
        if s.skipped != 0 {
            writeln!(out, "overflow,0,{},0,0,0,0,0,0", s.skipped)?;
        }
        out.flush()?;
        Ok(())
    }
}
