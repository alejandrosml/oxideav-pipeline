//! Pictures in a decoder's native buffer ([`Frame::Surface`]) reach the
//! sinks that said they import them, untouched, and nothing else.
//!
//! The mock hardware decoder has a native buffer for every picture and
//! counts the times one is copied out. It hands the buffer over when
//! asked, like a real one; its `rude` twin does so without being asked,
//! against the contract, to pin that no sink pays for such a decoder.
//! Serial and pipelined runs behave alike.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use oxideav_core::registry::CodecInfo;
use oxideav_core::{
    CodecCapabilities, CodecId, CodecParameters, Decoder, Error, Frame, MediaType, ObjectRef,
    Packet, PacketSource, PixelFormat, Result, RuntimeContext, StreamInfo, SurfaceFrame,
    SurfaceHandle, SurfaceKind, TimeBase, VideoFrame, VideoPlane, VideoSurface,
    packet::PacketFlags,
};
use oxideav_pipeline::{Executor, Job, JobSink};

const PICTURES: i64 = 40;

/// A 4×2 4:2:0 picture of one value, standing for a `CVPixelBuffer`.
#[derive(Debug)]
struct Buffer {
    value: u8,
    copies: AtomicUsize,
}

impl VideoSurface for Buffer {
    fn handle(&self) -> SurfaceHandle<'_> {
        // SAFETY: only this test reads the pointer, as the `Buffer` it is.
        SurfaceHandle::CvPixelBuffer(unsafe { ObjectRef::new(NonNull::from(self).cast()) })
    }
    fn to_video_frame(&self) -> Result<VideoFrame> {
        self.copies.fetch_add(1, Ordering::SeqCst);
        if self.value == u8::MAX {
            return Err(Error::other("unreadable buffer"));
        }
        let plane = |stride, len| VideoPlane {
            stride,
            data: vec![self.value; len],
        };
        Ok(VideoFrame {
            pts: None,
            planes: vec![plane(4, 8), plane(2, 2), plane(2, 2)],
        })
    }
}

struct HwDecoder {
    codec: CodecId,
    /// Return native buffers.
    surfaces: bool,
    ready: VecDeque<Frame>,
}

fn make_decoder(p: &CodecParameters) -> Result<Box<dyn Decoder>> {
    let asked = p.accepted_surfaces.contains(&SurfaceKind::CvPixelBuffer);
    Ok(Box::new(HwDecoder {
        codec: p.codec_id.clone(),
        surfaces: asked || p.codec_id.as_str() == "rude",
        ready: VecDeque::new(),
    }))
}

impl Decoder for HwDecoder {
    fn codec_id(&self) -> &CodecId {
        &self.codec
    }
    fn send_packet(&mut self, p: &Packet) -> Result<()> {
        let buffer = Arc::new(Buffer {
            value: p.data[0],
            copies: AtomicUsize::new(0),
        });
        let frame = Frame::Surface(SurfaceFrame::new(p.pts, buffer));
        self.ready.push_back(match self.surfaces {
            true => frame,
            false => frame.into_memory()?,
        });
        Ok(())
    }
    fn receive_frame(&mut self) -> Result<Frame> {
        self.ready.pop_front().ok_or(Error::NeedMore)
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// One packet a picture, whose byte is the picture's value; `broken` in the
/// URI makes picture 5 one that cannot be copied out.
struct Source(Vec<StreamInfo>, i64, bool);

impl PacketSource for Source {
    fn streams(&self) -> &[StreamInfo] {
        &self.0
    }
    fn next_packet(&mut self) -> Result<Packet> {
        let pts = self.1;
        if pts == PICTURES {
            return Err(Error::Eof);
        }
        self.1 += 1;
        Ok(Packet {
            stream_index: 0,
            time_base: TimeBase::new(1, 25),
            pts: Some(pts),
            dts: Some(pts),
            duration: Some(1),
            flags: PacketFlags::default(),
            data: vec![if self.2 && pts == 5 {
                u8::MAX
            } else {
                pts as u8
            }],
        })
    }
}

fn open(uri: &str) -> Result<Box<dyn PacketSource>> {
    let codec = if uri.contains("rude") {
        "rude"
    } else {
        "polite"
    };
    let mut params = CodecParameters::video(CodecId::new(codec));
    params.width = Some(4);
    params.height = Some(2);
    params.pixel_format = Some(PixelFormat::Yuv420P);
    let stream = StreamInfo {
        index: 0,
        time_base: TimeBase::new(1, 25),
        duration: Some(PICTURES),
        start_time: Some(0),
        params,
    };
    Ok(Box::new(Source(vec![stream], 0, uri.contains("broken"))))
}

/// Keeps what it is given. `accepts` is what it says it imports.
struct Player {
    accepts: Vec<SurfaceKind>,
    got: Arc<Mutex<Vec<Frame>>>,
}

impl JobSink for Player {
    fn start(&mut self, _streams: &[StreamInfo]) -> Result<()> {
        Ok(())
    }
    fn write_packet(&mut self, _kind: MediaType, _pkt: &Packet) -> Result<()> {
        unreachable!("decoded track")
    }
    fn write_frame(&mut self, _kind: MediaType, frm: &Frame) -> Result<()> {
        self.got.lock().unwrap().push(frm.clone());
        Ok(())
    }
    fn accepted_surfaces(&self) -> &[SurfaceKind] {
        &self.accepts
    }
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Play `track` into a sink accepting `accepts`.
fn play(track: serde_json::Value, accepts: &[SurfaceKind], threads: usize) -> Vec<Frame> {
    let mut ctx = RuntimeContext::new();
    for id in ["polite", "rude"] {
        ctx.codecs.register(
            CodecInfo::new(CodecId::new(id))
                .capabilities(CodecCapabilities::video("mock_hw").with_decode())
                .decoder(make_decoder),
        );
    }
    ctx.sources.register_packets("srf", open);
    let job = serde_json::json!({ "@display": { "video": [track] } }).to_string();
    let job = Job::from_json(&job).expect("job");
    let got = Arc::new(Mutex::new(Vec::new()));
    let sink = Player {
        accepts: accepts.to_vec(),
        got: got.clone(),
    };
    Executor::new(&job, &ctx)
        .with_sink_override("@display", Box::new(sink))
        .with_threads(threads)
        .run()
        .expect("run");
    std::mem::take(&mut *got.lock().unwrap())
}

fn assert_ordinary(frames: &[Frame], what: &str) {
    assert_eq!(frames.len() as i64, PICTURES, "{what}");
    for (n, f) in frames.iter().enumerate() {
        let Frame::Video(v) = f else {
            panic!("{what}: picture {n} is {f:?}");
        };
        assert_eq!(v.pts, Some(n as i64), "{what}");
        assert!(
            v.planes
                .iter()
                .all(|p| p.data.iter().all(|&b| b == n as u8)),
            "{what}: {v:?}"
        );
    }
}

const CV: &[SurfaceKind] = &[SurfaceKind::CvPixelBuffer];

#[test]
fn a_sink_that_never_heard_of_surfaces_gets_ordinary_frames() {
    for threads in [1, 4] {
        for uri in ["srf://polite", "srf://rude"] {
            let got = play(serde_json::json!({ "from": uri }), &[], threads);
            assert_ordinary(&got, &format!("{uri}, {threads} threads"));
        }
    }
}

#[test]
fn a_sink_that_imports_surfaces_gets_the_decoders_own_buffer() {
    for threads in [1, 4] {
        let got = play(serde_json::json!({ "from": "srf://polite" }), CV, threads);
        assert_eq!(got.len() as i64, PICTURES);
        for (n, f) in got.iter().enumerate() {
            let Frame::Surface(s) = f else {
                panic!("picture {n} is {f:?}");
            };
            assert_eq!(s.pts, Some(n as i64));
            let SurfaceHandle::CvPixelBuffer(object) = s.surface.handle() else {
                panic!("another kind");
            };
            let at: *mut c_void = object.as_ptr();
            // SAFETY: the mock decoder made this handle from a `Buffer`
            // that `s` keeps alive.
            let buffer = unsafe { &*at.cast::<Buffer>() };
            assert_eq!(buffer.value, n as u8);
            assert_eq!(buffer.copies.load(Ordering::SeqCst), 0, "copied on the way");
        }
    }
}

/// A conversion works on samples, so the decoder is not asked for
/// buffers, and one that hands them over regardless changes nothing.
#[test]
fn a_track_with_a_stage_in_between_carries_ordinary_frames() {
    for threads in [1, 4] {
        for uri in ["srf://polite", "srf://rude"] {
            let track = serde_json::json!({ "convert": "gray8", "input": { "from": uri } });
            let got = play(track, CV, threads);
            assert_eq!(got.len() as i64, PICTURES, "{uri}");
            assert!(
                got.iter()
                    .all(|f| matches!(f, Frame::Video(v) if v.planes.len() == 1)),
                "{uri}: {got:?}"
            );
        }
    }
}

#[test]
fn a_buffer_that_cannot_be_copied_out_costs_one_picture() {
    for threads in [1, 4] {
        let got = play(
            serde_json::json!({ "from": "srf://rude-broken" }),
            &[],
            threads,
        );
        let pts: Vec<i64> = got.iter().filter_map(Frame::pts).collect();
        let want: Vec<i64> = (0..PICTURES).filter(|&n| n != 5).collect();
        assert_eq!(pts, want);
    }
}
