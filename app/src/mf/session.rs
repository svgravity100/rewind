//! Rotate the MP4 sink, not the NVIDIA encoder. Repeated NVENC sessions on
//! some drivers retain Windows handles even after the sink is finalized.
//! The transform stays on the recorder's writer thread; only the drained
//! MP4 sink crosses to the finalizer. Other encoders use the usual sink writer.
use super::*;
use std::time::{Duration, Instant};
use windows::core::VARIANT;
use windows::Win32::System::Com::CoTaskMemFree;

#[cfg(test)]
pub(crate) mod tests;

pub enum VideoFrame<'a> {
    Nv12(&'a [u8]),
    Texture(&'a IMFSample),
}

/// One fixed recording format and DXGI manager per capture epoch.
#[derive(Default)]
pub struct SegmentEncoder {
    session: Option<Nvenc>,
    backend: Option<Backend>,
    generation: u64,
    retrying: bool,
    probe: Probe,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Backend {
    Nvenc,
    Standard,
}

#[derive(Default)]
enum Probe {
    #[default]
    Ready,
    Cooldown(Instant),
    Unsupported,
}

impl SegmentEncoder {
    /// The backend of the last successfully opened writer.
    pub fn using_standard(&self) -> bool {
        self.backend == Some(Backend::Standard)
    }

    /// Changes only when a successfully opened segment uses a different backend.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[cfg(test)]
    pub(crate) fn using_nvenc(&self) -> bool {
        self.session.is_some()
    }

    #[cfg(test)]
    pub(crate) fn delay_next_nvenc_output(&mut self, delay: Duration) {
        self.session.as_mut().unwrap().output_delay = Some(delay);
    }

    #[cfg(test)]
    pub(crate) fn suppress_nvenc_events(&mut self) {
        self.session.as_mut().unwrap().suppress_events = true;
    }

    #[cfg(test)]
    pub(crate) fn expire_nvenc_cooldown(&mut self) {
        tests::expire_cooldown(self);
    }

    pub fn open(
        &mut self,
        path: Option<&Path>,
        (w, h): (u32, u32),
        fps: u32,
        bitrate: u32,
        codec: Codec,
        manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<(VideoSegWriter, Option<MemoryVideo>), VideoError> {
        startup()?;
        if self.session.is_none() && self.should_probe(Instant::now()) {
            match Nvenc::new(w, h, fps, bitrate, codec, manager) {
                Ok(Some(session)) => self.session = Some(session),
                Ok(None) => self.unsupported(),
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
            match session.start() {
                Ok(ty) => {
                    let writer = match Nvenc::open_sink(sink, &ty, fps) {
                        Ok(writer) => writer,
                        Err(err) => {
                            // The transform started, so discard it, but a
                            // muxer failure does not count against NVENC.
                            self.abort();
                            return Err(err);
                        }
                    };
                    self.probe = Probe::Ready;
                    self.opened(Backend::Nvenc);
                    return Ok(writer);
                }
                Err(err) => self.failed(&err),
            }
        }
        let writer = match (path, manager) {
            (None, _) => {
                VideoSegWriter::create_memory_classified(w, h, fps, bitrate, codec, manager)
                    .map(|(writer, mem)| (writer, Some(mem)))
            }
            (Some(p), Some(m)) => {
                VideoSegWriter::create_with(p, w, h, fps, bitrate, codec, true, Some(m))
                    .map(|writer| (writer, None))
            }
            (Some(p), None) => VideoSegWriter::create(p, w, h, fps, bitrate, codec)
                .map(|writer| (writer, None))
                .map_err(Into::into),
        }?;
        self.opened(Backend::Standard);
        Ok(writer)
    }

    fn opened(&mut self, backend: Backend) {
        let previous = self.backend.replace(backend);
        if previous.is_some_and(|previous| previous != backend) {
            self.generation += 1;
        }
        let msg = match (previous, backend) {
            (Some(Backend::Standard), Backend::Nvenc) => "Возврат к постоянному кодировщику",
            (None | Some(Backend::Nvenc), Backend::Standard)
                if !matches!(self.probe, Probe::Unsupported) =>
            {
                "Переход на резервный кодировщик"
            }
            _ => return,
        };
        crate::error_log::record("NVENC", msg);
    }

    fn failed(&mut self, err: &str) {
        self.fail_at(Instant::now());
        crate::error_log::record("NVENC", err);
        if matches!(self.probe, Probe::Cooldown(_)) {
            crate::error_log::record("NVENC", "Повторная попытка через 60 с на границе сегмента");
        }
    }

    fn should_probe(&self, now: Instant) -> bool {
        match self.probe {
            Probe::Ready => true,
            Probe::Cooldown(until) => now >= until,
            Probe::Unsupported => false,
        }
    }

    fn unsupported(&mut self) {
        self.probe = Probe::Unsupported;
    }

    fn fail_at(&mut self, now: Instant) {
        // After the second consecutive failure (including a failed cooldown
        // probe), wait for another segment boundary at least 60 seconds away.
        self.abort();
        if self.retrying {
            self.probe = Probe::Cooldown(now + RETRY_COOLDOWN);
        }
        self.retrying = true;
    }

    fn drained(&mut self) {
        self.retrying = false;
    }

    pub fn abort(&mut self) {
        self.session = None;
    }

    pub fn write(
        &mut self,
        writer: &mut VideoSegWriter,
        input: VideoFrame<'_>,
        index: u64,
    ) -> Result<(), VideoError> {
        let Some(session) = &mut self.session else {
            return match input {
                VideoFrame::Texture(sample) if self.using_standard() => {
                    writer.write_sample_classified(sample, index)
                }
                VideoFrame::Texture(sample) => {
                    writer.write_sample(sample, index).map_err(Into::into)
                }
                VideoFrame::Nv12(bytes) => writer.write(bytes, index).map_err(Into::into),
            };
        };
        let result = session.input(writer, input, index);
        result.inspect_err(|error| self.note_nvenc_error(error))
    }

    pub fn drain(&mut self, writer: &VideoSegWriter) -> Result<(), String> {
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        match session.drain(writer) {
            Ok(()) => {
                self.drained();
                Ok(())
            }
            Err(error) => {
                self.note_nvenc_error(&error);
                Err(error.into())
            }
        }
    }

    fn note_nvenc_error(&mut self, error: &VideoError) {
        match error {
            // This sink only muxes compressed output. A sink error abandons
            // the segment, but says nothing about encoder health.
            VideoError::Sink(_) => self.abort(),
            VideoError::Other(message) | VideoError::StandardEncoder(message) => {
                self.failed(message)
            }
        }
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
    #[cfg(test)]
    output_delay: Option<Duration>,
    #[cfg(test)]
    suppress_events: bool,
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
                return Ok(None);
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
                #[cfg(test)]
                output_delay: None,
                #[cfg(test)]
                suppress_events: false,
            }))
        }
    }

    fn start(&mut self) -> Result<IMFMediaType, String> {
        self.first = true;
        let err = e("Начало сегмента NVENC");
        // SAFETY: the previous stream has drained.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(&err)?;
            self.transform.GetOutputCurrentType(0).map_err(&err)
        }
    }

    fn open_sink(
        sink: Option<IMFSinkWriter>,
        ty: &IMFMediaType,
        fps: u32,
    ) -> Result<(VideoSegWriter, Option<MemoryVideo>), VideoError> {
        let err = e("Начало записи MP4");
        // SAFETY: both media types are identical; the sink only packages
        // already compressed samples.
        unsafe {
            let begin = |w: IMFSinkWriter| {
                let stream = w.AddStream(ty).map_err(&err)?;
                w.SetInputMediaType(stream, ty, None).map_err(&err)?;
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
    ) -> Result<(), VideoError> {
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

    fn drain(&mut self, writer: &VideoSegWriter) -> Result<(), VideoError> {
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
            return Err(format!("NVENC: потеряно кадров: {}", self.pending.len()).into());
        }
        Ok(())
    }

    fn pump(&mut self, writer: &VideoSegWriter, draining: bool) -> Result<(), VideoError> {
        let err = e("Событие NVENC");
        pump_events(draining, || {
            #[cfg(test)]
            if self.suppress_events {
                return Ok((None, self.pending.len()));
            }
            // SAFETY: the event queue belongs to this transform and has a
            // single consumer on the writer thread.
            let kind = unsafe {
                let event = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Err(x) if x.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        return Ok((None, self.pending.len()));
                    }
                    result => result.map_err(&err)?,
                };
                event.GetStatus().map_err(&err)?.ok().map_err(&err)?;
                MF_EVENT_TYPE(event.GetType().map_err(&err)? as i32)
            };
            if kind == METransformHaveOutput {
                self.output(writer)?;
            }
            Ok((Some(kind), self.pending.len()))
        })
    }

    fn output(&mut self, writer: &VideoSegWriter) -> Result<(), VideoError> {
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
            #[cfg(test)]
            if let Some(delay) = self.output_delay.take() {
                std::thread::sleep(delay);
            }
            writer
                .w
                .WriteSample(writer.stream, &sample)
                .map_err(|error| VideoError::Sink(e("Запись кадра NVENC")(error)))?;
            self.first = false;
        }
        Ok(())
    }
}

const EVENT_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_COOLDOWN: Duration = Duration::from_secs(60);

fn pump_events(
    draining: bool,
    mut step: impl FnMut() -> Result<(Option<MF_EVENT_TYPE>, usize), VideoError>,
) -> Result<(), VideoError> {
    let target = if draining {
        METransformDrainComplete
    } else {
        METransformNeedInput
    };
    let mut last_progress = Instant::now();
    loop {
        // Poll first: a sample write can block with the next event already
        // queued. Useful output buys a fresh idle budget; unrelated events
        // do not postpone the deadline.
        let (kind, pending) = step()?;
        if kind == Some(METransformHaveOutput) {
            last_progress = Instant::now();
            continue;
        }
        if kind == Some(target) {
            return Ok(());
        }
        if kind == Some(MEError) {
            return Err("Ошибка асинхронного кодировщика NVENC".into());
        }
        if last_progress.elapsed() >= EVENT_TIMEOUT {
            let phase = if draining {
                "дренирование"
            } else {
                "ожидание входа"
            };
            return Err(format!("NVENC не отвечает ({phase}; кадров в очереди: {pending})").into());
        }
        if kind.is_none() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
