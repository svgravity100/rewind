//! Rotate the MP4 sink, not the NVIDIA encoder. Repeated NVENC sessions on
//! some drivers retain Windows handles even after the sink is finalized.
//! The transform stays on the recorder's writer thread; only the drained
//! MP4 sink crosses to the finalizer. Other encoders use the usual sink writer.
use super::*;
use std::time::{Duration, Instant};
use windows::core::VARIANT;
use windows::Win32::System::Com::CoTaskMemFree;

pub enum VideoFrame<'a> {
    Nv12(&'a [u8]),
    Texture(&'a IMFSample),
}

/// One fixed recording format and DXGI manager per capture epoch.
#[derive(Default)]
pub struct SegmentEncoder {
    session: Option<Nvenc>,
    standard: bool,
    retrying: bool,
}

impl SegmentEncoder {
    pub fn using_standard(&self) -> bool {
        self.standard
    }

    #[cfg(test)]
    pub(crate) fn using_nvenc(&self) -> bool {
        self.session.is_some()
    }

    pub fn open(
        &mut self,
        path: Option<&Path>,
        (w, h): (u32, u32),
        fps: u32,
        bitrate: u32,
        codec: Codec,
        manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<(VideoSegWriter, Option<MemoryVideo>), String> {
        startup()?;
        if self.session.is_none() && !self.standard {
            match Nvenc::new(w, h, fps, bitrate, codec, manager) {
                Ok(Some(session)) => self.session = Some(session),
                Ok(None) => self.standard = true,
                Err(err) => self.failed(&err),
            }
        }
        if let Some(session) = &mut self.session {
            // Opening the file is independent of starting the transform.
            // A missing directory or a full disk is not an encoder failure.
            let sink = match path {
                Some(p) => {
                    // SAFETY: MF is initialized, and p lives through creation.
                    Some(unsafe { sink_writer(p, false, None) }.map_err(e("Запись MP4"))?)
                }
                None => None,
            };
            match session.start(sink, fps) {
                Ok(writer) => return Ok(writer),
                Err(err) => self.failed(&err),
            }
        }
        match (path, manager) {
            (None, _) => VideoSegWriter::create_memory(w, h, fps, bitrate, codec, manager)
                .map(|(writer, mem)| (writer, Some(mem))),
            (Some(p), Some(m)) => VideoSegWriter::create_gpu(p, w, h, fps, bitrate, codec, m)
                .map(|writer| (writer, None)),
            (Some(p), None) => {
                VideoSegWriter::create(p, w, h, fps, bitrate, codec).map(|writer| (writer, None))
            }
        }
    }

    fn failed(&mut self, err: &str) {
        // Retry once with a fresh transform after a transient fault. Two
        // consecutive failures select the standard writer for this epoch.
        self.abort();
        self.standard = self.retrying;
        self.retrying = true;
        crate::error_log::record("NVENC", err);
    }

    pub fn abort(&mut self) {
        self.session = None;
    }

    pub fn write(
        &mut self,
        writer: &mut VideoSegWriter,
        input: VideoFrame<'_>,
        index: u64,
    ) -> Result<(), String> {
        let Some(session) = &mut self.session else {
            return match input {
                VideoFrame::Texture(sample) => writer.write_sample(sample, index),
                VideoFrame::Nv12(bytes) => writer.write(bytes, index),
            };
        };
        let result = session.input(writer, input, index);
        if let Err(err) = &result {
            self.failed(err);
        }
        result
    }

    pub fn drain(&mut self, writer: &VideoSegWriter) -> Result<(), String> {
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        let result = session.drain(writer);
        if let Err(err) = &result {
            self.failed(err);
        } else {
            self.retrying = false;
        }
        result
    }
}

#[test]
#[ignore = "requires NVIDIA HEVC"]
fn nvenc_recovers_after_missing_output_directory() {
    com_init();
    let path = std::env::temp_dir()
        .join(format!("rewind-missing-{}", std::process::id()))
        .join("segment.mp4");
    let mut encoder = SegmentEncoder::default();
    assert!(encoder
        .open(Some(&path), (640, 360), 60, 1_000_000, Codec::Hevc, None)
        .is_err());
    encoder.abort();
    let (mut writer, memory) = encoder
        .open(None, (640, 360), 60, 1_000_000, Codec::Hevc, None)
        .unwrap();
    assert!(
        encoder.using_nvenc(),
        "a disk error disabled persistent encoding"
    );
    encoder
        .write(
            &mut writer,
            VideoFrame::Nv12(&vec![128; 640 * 360 * 3 / 2]),
            0,
        )
        .unwrap();
    encoder.drain(&writer).unwrap();
    writer.finish().unwrap();
    assert_eq!(
        crate::mp4::parse(memory.unwrap().bytes().unwrap())
            .unwrap()
            .frames
            .len(),
        1
    );
}

/// Own the activation, including during partial initialization failures.
struct Activation(IMFActivate);

impl Drop for Activation {
    fn drop(&mut self) {
        // SAFETY: this is our own MFT, never one borrowed from a sink writer.
        unsafe {
            let _ = self.0.ShutdownObject();
        }
    }
}

fn preferred_encoder(subtype: GUID) -> windows::core::Result<Option<IMFActivate>> {
    let filter = |subtype| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut list = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: MFTEnumEx returns count initialized COM references in a
    // CoTaskMem array. Move out the preferred one, release all others and
    // free just the allocation, including when no encoder matched.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&filter(MFVideoFormat_NV12)),
            Some(&filter(subtype)),
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            return Ok(None);
        }
        let entries = std::slice::from_raw_parts_mut(list, count as usize);
        let first = entries.first_mut().and_then(Option::take);
        std::ptr::drop_in_place(entries);
        CoTaskMemFree(Some(list.cast()));
        Ok(first)
    }
}

struct Nvenc {
    _activation: Activation,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    api: ICodecAPI,
    pending: VecDeque<i64>,
    first: bool,
}

impl Nvenc {
    fn new(
        w: u32,
        h: u32,
        fps: u32,
        bitrate: u32,
        codec: Codec,
        manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<Option<Self>, String> {
        let (subtype, profile) = match codec {
            Codec::H264 => (MFVideoFormat_H264, eAVEncH264VProfile_High.0 as u32),
            Codec::Hevc => (MFVideoFormat_HEVC, eAVEncH265VProfile_Main_420_8.0 as u32),
        };
        let Some(act) = preferred_encoder(subtype).map_err(e("Выбор кодировщика"))?
        else {
            return Ok(None);
        };
        // SAFETY: COM/MF are initialized on this thread. The caller retains
        // the manager for the epoch; ProcessMessage takes its IUnknown pointer.
        unsafe {
            let mut vendor = [0; 32];
            let mut len = 0;
            if act
                .GetString(
                    &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute,
                    &mut vendor,
                    Some(&mut len),
                )
                .is_err()
                || !vendor[..len as usize]
                    .iter()
                    .copied()
                    .eq("VEN_10DE".encode_utf16())
            {
                return Ok(None);
            }
            let err = e("Настройка NVENC");
            let transform: IMFTransform = act.ActivateObject().map_err(&err)?;
            let activation = Activation(act);
            let events = transform.cast().map_err(&err)?;
            let api: ICodecAPI = transform.cast().map_err(&err)?;
            transform
                .GetAttributes()
                .map_err(&err)?
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .map_err(&err)?;
            if let Some(m) = manager {
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize)
                    .map_err(&err)?;
            }
            let out = video_type(&subtype, w, h, fps).map_err(&err)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate).map_err(&err)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile).map_err(&err)?;
            let _ = out.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, fps);
            let input = video_type(&MFVideoFormat_NV12, w, h, fps).map_err(&err)?;
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, w).map_err(&err)?;
            let _ = input.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            // Same best-effort peak-constrained VBR as the normal sink writer.
            for (key, value) in [
                (
                    CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
                ),
                (CODECAPI_AVEncCommonMeanBitRate, bitrate),
                (
                    CODECAPI_AVEncCommonMaxBitRate,
                    bitrate.saturating_mul(3) / 2,
                ),
                (CODECAPI_AVEncMPVGOPSize, fps),
                (CODECAPI_AVEncMPVDefaultBPictureCount, 0),
            ] {
                let _ = api.SetValue(&key, &VARIANT::from(value));
            }
            transform.SetOutputType(0, &out, 0).map_err(&err)?;
            transform.SetInputType(0, &input, 0).map_err(&err)?;
            let flags = transform.GetOutputStreamInfo(0).map_err(&err)?.dwFlags;
            if flags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                return Err("NVENC не выдаёт собственные образцы".into());
            }
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(&err)?;
            Ok(Some(Self {
                _activation: activation,
                transform,
                events,
                api,
                pending: VecDeque::new(),
                first: true,
            }))
        }
    }

    fn start(
        &mut self,
        sink: Option<IMFSinkWriter>,
        fps: u32,
    ) -> Result<(VideoSegWriter, Option<MemoryVideo>), String> {
        self.first = true;
        let err = e("Начало сегмента NVENC");
        // SAFETY: the previous stream has drained. Both media types are
        // identical: the sink only packages already compressed samples.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(&err)?;
            let ty = self.transform.GetOutputCurrentType(0).map_err(&err)?;
            let begin = |w: IMFSinkWriter| {
                let stream = w.AddStream(&ty).map_err(&err)?;
                w.SetInputMediaType(stream, &ty, None).map_err(&err)?;
                w.BeginWriting().map_err(&err)?;
                Ok(VideoSegWriter {
                    w,
                    stream,
                    fps,
                    finalized: None,
                })
            };
            match sink {
                Some(sw) => Ok((begin(sw)?, None)),
                None => VideoSegWriter::memory_sink(false, None, begin)
                    .map(|(writer, mem)| (writer, Some(mem))),
            }
        }
    }

    fn input(
        &mut self,
        writer: &VideoSegWriter,
        frame: VideoFrame<'_>,
        index: u64,
    ) -> Result<(), String> {
        self.pump(writer, false)?;
        let t = index as i64 * HNS / writer.fps as i64;
        let dur = HNS / writer.fps as i64;
        let err = e("Кадр NVENC");
        // SAFETY: the freshly converted texture or owned CPU sample is live
        // throughout ProcessInput; the MFT retains any references it needs.
        unsafe {
            let owned;
            let sample = match frame {
                VideoFrame::Nv12(bytes) => {
                    owned = sample_from(bytes, t, dur).map_err(&err)?;
                    &owned
                }
                VideoFrame::Texture(sample) => {
                    sample.SetSampleTime(t).map_err(&err)?;
                    sample.SetSampleDuration(dur).map_err(&err)?;
                    sample
                }
            };
            if self.first && self.pending.is_empty() {
                self.api
                    .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))
                    .map_err(&err)?;
            }
            self.transform.ProcessInput(0, sample, 0).map_err(&err)?;
        }
        self.pending.push_back(t);
        Ok(())
    }

    fn drain(&mut self, writer: &VideoSegWriter) -> Result<(), String> {
        // SAFETY: no more input is accepted until DrainComplete and the
        // next START_OF_STREAM. This does not destroy the hardware session.
        unsafe {
            for msg in [MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_COMMAND_DRAIN] {
                self.transform
                    .ProcessMessage(msg, 0)
                    .map_err(e("Завершение NVENC"))?;
            }
        }
        self.pump(writer, true)?;
        if !self.pending.is_empty() {
            return Err(format!("NVENC: потеряно кадров: {}", self.pending.len()));
        }
        Ok(())
    }

    fn pump(&mut self, writer: &VideoSegWriter, draining: bool) -> Result<(), String> {
        // Never block GetEvent indefinitely on device loss. Only wait when
        // out of input credits or when a segment needs the last samples.
        let deadline = Instant::now() + Duration::from_secs(3);
        let err = e("Событие NVENC");
        loop {
            if Instant::now() >= deadline {
                return Err("NVENC не отвечает".into());
            }
            // SAFETY: the event queue belongs to this transform and has a
            // single consumer on the writer thread.
            let kind = unsafe {
                let event = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Err(x) if x.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    result => result.map_err(&err)?,
                };
                event.GetStatus().map_err(&err)?.ok().map_err(&err)?;
                MF_EVENT_TYPE(event.GetType().map_err(&err)? as i32)
            };
            if kind == METransformHaveOutput {
                self.output(writer)?;
            } else if (kind == METransformNeedInput && !draining)
                || (kind == METransformDrainComplete && draining)
            {
                return Ok(());
            } else if kind == MEError {
                return Err("Ошибка асинхронного кодировщика NVENC".into());
            }
        }
    }

    fn output(&mut self, writer: &VideoSegWriter) -> Result<(), String> {
        // SAFETY: the transform supplies the sample. Take ownership of both
        // COM outputs exactly once, including on a failed ProcessOutput.
        unsafe {
            let mut db = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0;
            let result = self.transform.ProcessOutput(0, &mut db, &mut status);
            let sample = ManuallyDrop::take(&mut db[0].pSample);
            ManuallyDrop::drop(&mut db[0].pEvents);
            result.map_err(e("Получение кадра NVENC"))?;
            let sample = sample.ok_or("NVENC не выдал кадр")?;
            // The fast MP4 copy path needs presentation order, including
            // gaps in static scenes. A driver may ignore the B-frame option.
            let time = sample.GetSampleTime().map_err(e("Время кадра NVENC"))?;
            if self.pending.pop_front() != Some(time) {
                return Err("NVENC изменил порядок или время кадров".into());
            }
            if self.first && sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 0 {
                return Err("Сегмент NVENC начался не с ключевого кадра".into());
            }
            writer
                .w
                .WriteSample(writer.stream, &sample)
                .map_err(e("Запись кадра NVENC"))?;
            self.first = false;
        }
        Ok(())
    }
}
