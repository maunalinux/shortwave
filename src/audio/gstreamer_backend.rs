// Shortwave - gstreamer_backend.rs
// Copyright (C) 2021-2026  Felix Häcker <haeckerfelix@gnome.org>
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.

use std::cell::OnceCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_channel::Sender;
use encoding_rs::{SHIFT_JIS, WINDOWS_1252};
use glib::clone;
use gstreamer::prelude::*;
use gstreamer::{Bin, Element, MessageView, PadProbeReturn, PadProbeType, Pipeline, State};
use gstreamer_audio::{StreamVolume, StreamVolumeFormat};
use gtk::glib;

use crate::audio::SwPlaybackState;

#[rustfmt::skip]
//////////////////////////////////////////////////////////////////////////////////////////////////////////
//                                                                                                      //
//  # Gstreamer Pipeline                                                                                //
//                                           -----     (   -------------   )                            //
//                                          |     | -> (  | recorderbin |  )                            //
//   --------------      --------------     |     |    (   -------------   )                            //
//  | uridecodebin | -> | audioconvert | -> | tee |                                                     //
//   --------------      --------------     |     |     ---------------      -------      -----------   //
//                                          |     | -> | audioresample | -> | queue | -> | audiosink |  //
//                                           -----      ---------------      -------      -----------   //
//                                                                                                      //
//////////////////////////////////////////////////////////////////////////////////////////////////////////

#[derive(Clone)]
pub enum GstreamerChange {
    Title(String),
    PlaybackState(SwPlaybackState),
    Volume(f64),
    Failure(String),
}

#[derive(Default, Debug)]
struct BufferingState {
    buffering: bool,
    buffering_probe: Option<(gstreamer::Pad, gstreamer::PadProbeId)>,
    is_live: Option<bool>,
}

impl BufferingState {
    fn reset(&mut self) {
        self.buffering = false;
        if let Some((pad, probe_id)) = self.buffering_probe.take() {
            debug!("Removing extra buffering probe");
            pad.remove_probe(probe_id);
        }
        self.is_live = None;
    }
}

#[derive(Debug)]
pub struct GstreamerBackend {
    pipeline: Pipeline,
    recorderbin: Arc<Mutex<Option<Bin>>>,
    current_title: Arc<Mutex<String>>,
    buffering_state: Arc<Mutex<BufferingState>>,
    bus_watch_guard: OnceCell<gstreamer::bus::BusWatchGuard>,
    sender: Sender<GstreamerChange>,
}

impl GstreamerBackend {
    pub fn new(gst_sender: Sender<GstreamerChange>) -> Self {
        let audiosink = Self::audiosink();

        // create gstreamer pipeline
        let pipeline_launch = format!(
            "uridecodebin name=uridecodebin use-buffering=true buffer-duration=6000000000 ! audioconvert name=audioconvert ! audioresample name=audioresample ! tee name=tee ! queue ! {audiosink} name=audiosink"
        );
        let pipeline = gstreamer::parse::launch(&pipeline_launch)
            .expect("Unable to create gstreamer pipeline");
        let pipeline = pipeline.downcast::<gstreamer::Pipeline>().unwrap();
        pipeline.set_message_forward(true);

        // The recorderbin gets added / removed dynamically to the pipeline
        let recorderbin = Arc::new(Mutex::new(None));

        // Current title
        // We need this variable to check if the title have changed.
        let current_title = Arc::new(Mutex::new(String::new()));

        // Buffering state
        let buffering_state = Arc::new(Mutex::new(BufferingState::default()));

        let mut gstreamer_backend = Self {
            pipeline,
            recorderbin,
            current_title,
            buffering_state,
            bus_watch_guard: OnceCell::default(),
            sender: gst_sender,
        };

        gstreamer_backend.setup_signals();
        gstreamer_backend
    }

    fn setup_signals(&mut self) {
        let audiosink = self
            .pipeline
            .by_name("audiosink")
            .expect("Could not find audiosink in pipeline");
        if audiosink.has_property("volume") {
            // Update volume from platform audiosink
            audiosink.connect_notify(
                Some("volume"),
                clone!(
                    #[strong(rename_to = sender)]
                    self.sender,
                    move |element, _| {
                        let sink_volume: f64 = element.property("volume");
                        let new_volume = StreamVolume::convert_volume(
                            StreamVolumeFormat::Linear,
                            StreamVolumeFormat::Cubic,
                            sink_volume,
                        );

                        sender
                            .send_blocking(GstreamerChange::Volume(new_volume))
                            .unwrap();
                    }
                ),
            );

            // It's possible to mute the audio (!= 0.0) from audiosink side, so we should
            // handle this too by setting the volume to 0.0
            audiosink.connect_notify(
                Some("mute"),
                clone!(
                    #[strong(rename_to = sender)]
                    self.sender,
                    move |element, _| {
                        let mute: bool = element.property("mute");
                        if mute {
                            sender.send_blocking(GstreamerChange::Volume(0.0)).unwrap();
                        }
                    }
                ),
            );
        }

        // dynamically link uridecodebin element with audioconvert element
        let uridecodebin = self.pipeline.by_name("uridecodebin").unwrap();
        let audioconvert = self.pipeline.by_name("audioconvert").unwrap();
        uridecodebin.connect_pad_added(clone!(
            #[weak]
            audioconvert,
            move |_, src_pad| {
                let sink_pad = audioconvert
                    .static_pad("sink")
                    .expect("Failed to get static sink pad from audioconvert");
                if sink_pad.is_linked() {
                    return; // We are already linked. Ignoring.
                }

                let new_pad_caps = src_pad
                    .current_caps()
                    .expect("Failed to get caps of new pad.");
                let new_pad_struct = new_pad_caps
                    .structure(0)
                    .expect("Failed to get first structure of caps.");
                let new_pad_type = new_pad_struct.name();

                if new_pad_type.starts_with("audio/x-raw") {
                    // check if new_pad is audio
                    let _ = src_pad.link(&sink_pad);
                }
            }
        ));

        // listen for new pipeline / bus messages
        let bus = self.pipeline.bus().expect("Unable to get pipeline bus");
        let guard = bus
            .add_watch_local(clone!(
                #[weak(rename_to = pipeline)]
                self.pipeline,
                #[strong(rename_to = gst_sender)]
                self.sender,
                #[strong(rename_to = buffering_state)]
                self.buffering_state,
                #[weak(rename_to = current_title)]
                self.current_title,
                #[upgrade_or_panic]
                move |_, message| {
                    Self::parse_bus_message(
                        pipeline,
                        message,
                        gst_sender.clone(),
                        &buffering_state,
                        current_title,
                    );
                    glib::ControlFlow::Continue
                }
            ))
            .unwrap();
        self.bus_watch_guard.set(guard).unwrap();
    }

    pub fn set_state(&mut self, state: gstreamer::State) {
        debug!("Set playback state: {state:?}");

        if state == gstreamer::State::Playing {
            debug!("Start pipeline...");
            let mut buffering_state = self.buffering_state.lock().unwrap();
            buffering_state.reset();

            // Sinks can remember the device they were connected to, and explicitly request
            // the same device again, when a new stream gets played. Reset it, so the sink
            // keeps following the default audio output device (#547).
            let is_new_stream = self.pipeline.current_state() == gstreamer::State::Null;

            // Does the "device" property exists, and is writable?
            let audiosink = self.pipeline.by_name("audiosink").unwrap();
            let has_device_property = audiosink.find_property("device").is_some_and(|p| {
                p.value_type() == glib::Type::STRING
                    && p.flags().contains(glib::ParamFlags::WRITABLE)
            });

            // Does the "device" property have a value set? -> Clear it.
            if is_new_stream
                && has_device_property
                && audiosink.property::<Option<String>>("device").is_some()
            {
                audiosink.set_property("device", None::<String>);
            }
        }

        if state == gstreamer::State::Null {
            crate::utils::send(
                &self.sender,
                GstreamerChange::PlaybackState(SwPlaybackState::Stopped),
            );
            *self.current_title.lock().unwrap() = String::new();
        }

        let res = self.pipeline.set_state(state);

        if state > gstreamer::State::Null && res.is_err() {
            warn!("Failed to set pipeline to playing");
            crate::utils::send(
                &self.sender,
                GstreamerChange::PlaybackState(SwPlaybackState::Failure),
            );
            crate::utils::send(
                &self.sender,
                GstreamerChange::Failure("Failed to set pipeline to playing".into()),
            );
            let _ = self.pipeline.set_state(gstreamer::State::Null);
            return;
        }

        if state >= gstreamer::State::Paused {
            let mut buffering_state = self.buffering_state.lock().unwrap();
            if buffering_state.is_live.is_none() {
                let is_live = res == Ok(gstreamer::StateChangeSuccess::NoPreroll);
                debug!("Pipeline is live: {is_live}");
                buffering_state.is_live = Some(is_live);
            }
        }
    }

    pub fn state(&self) -> SwPlaybackState {
        let state = self
            .pipeline
            .state(gstreamer::ClockTime::from_mseconds(250))
            .1;
        match state {
            gstreamer::State::Playing => SwPlaybackState::Playing,
            _ => SwPlaybackState::Stopped,
        }
    }

    pub fn volume(&self) -> f64 {
        let v = if let Some(audiosink) = self.pipeline.by_name("audiosink") {
            audiosink.property("volume")
        } else {
            1.0
        };

        StreamVolume::convert_volume(StreamVolumeFormat::Linear, StreamVolumeFormat::Cubic, v)
    }

    pub fn set_volume(&self, volume: f64) {
        let audiosink = self
            .pipeline
            .by_name("audiosink")
            .expect("Could not find audiosink in pipeline");
        if audiosink.has_property("volume") {
            if volume != 0.0 && audiosink.has_property("mute") {
                audiosink.set_property("mute", false);
            }

            let sink_volume = StreamVolume::convert_volume(
                StreamVolumeFormat::Cubic,
                StreamVolumeFormat::Linear,
                volume,
            );
            audiosink.set_property("volume", sink_volume);
        } else {
            warn!("Native audiosink is required for changing the volume.")
        }
    }

    pub fn set_mute(&self, mute: bool) {
        let audiosink = self
            .pipeline
            .by_name("audiosink")
            .expect("Could not find audiosink in pipeline");
        if audiosink.has_property("mute") {
            audiosink.set_property("mute", mute);
        } else if audiosink.has_property("volume") {
            audiosink.set_property("volume", if mute { 0.0 } else { 1.0 });
        } else {
            warn!("Native audiosink is required for changing the volume.");
        }
    }

    pub fn set_source_uri(&mut self, source: &str) {
        debug!("Stop pipeline...");
        let _ = self.pipeline.set_state(State::Null);
        *self.current_title.lock().unwrap() = String::new();

        debug!("Set new source URI...");
        let uridecodebin = self.pipeline.by_name("uridecodebin").unwrap();
        uridecodebin.set_property("uri", source);
    }

    pub fn start_recording(&mut self, path: PathBuf) {
        if self.is_recording() {
            warn!("Unable to start recording: Already recording");
            return;
        }
        debug!("Creating new recorderbin...");

        // Create actual recorderbin
        let description = "queue name=queue ! audioconvert ! vorbisenc ! oggmux ! filesink name=filesink async=false";
        let recorderbin = gstreamer::parse::bin_from_description(description, true)
            .expect("Unable to create recorderbin");
        recorderbin.set_property("message-forward", true);

        // We need to set an offset, otherwise the length of the recorded title would be
        // wrong. Get current clock time and calculate offset
        let offset = Self::calculate_pipeline_offset(&self.pipeline);
        let queue_srcpad = recorderbin
            .by_name("queue")
            .unwrap()
            .static_pad("src")
            .unwrap();
        queue_srcpad.set_offset(offset.into_negative().try_into().unwrap_or_default());

        // Set recording path
        let filesink = recorderbin.by_name("filesink").unwrap();
        filesink.set_property("location", path.to_str().unwrap());

        // First try setting the recording bin to playing: if this fails we know this
        // before it potentially interfered with the other part of the pipeline
        recorderbin
            .set_state(gstreamer::State::Playing)
            .expect("Failed to start recording");

        // Add new recorderbin to the pipeline
        self.pipeline
            .add(&recorderbin)
            .expect("Unable to add recorderbin to pipeline");

        // Get our tee element by name, request a new source pad from it and then link
        // that to our recording bin to actually start receiving data
        let tee = self.pipeline.by_name("tee").unwrap();
        let tee_srcpad = tee
            .request_pad_simple("src_%u")
            .expect("Failed to request new pad from tee");
        let sinkpad = recorderbin
            .static_pad("sink")
            .expect("Failed to get sink pad from recorderbin");

        // Link tee srcpad with the sinkpad of the recorderbin
        tee_srcpad
            .link(&sinkpad)
            .expect("Unable to link tee srcpad with recorderbin sinkpad");

        *self.recorderbin.lock().unwrap() = Some(recorderbin);
        debug!("Started recording to {path:?}");
    }

    pub fn stop_recording(&mut self, discard_buffered_data: bool) {
        debug!(
            "Stop recording... (Discard buffered data: {:?})",
            discard_buffered_data
        );

        let recorderbin = self.recorderbin.lock().unwrap().take();
        let recorderbin = match recorderbin {
            None => {
                warn!("Unable to stop recording: No recording running");
                return;
            }
            Some(bin) => bin,
        };

        // Get the source pad of the tee that is connected to the recorderbin
        let recorderbin_sinkpad = recorderbin
            .static_pad("sink")
            .expect("Failed to get sink pad from recorderbin");

        let tee_srcpad = match recorderbin_sinkpad.peer() {
            Some(peer) => peer,
            None => return,
        };

        // Once the tee source pad is idle and we wouldn't interfere with any data flow,
        // unlink the tee and the recording bin and finalize the recording bin
        // by sending it an end-of-stream event
        //
        // Once the end-of-stream event is handled by the whole recording bin, we get an
        // end-of-stream message from it in the message handler and the shut down the
        // recording bin and remove it from the pipeline
        tee_srcpad.add_probe(
            PadProbeType::IDLE,
            clone!(
                #[weak(rename_to = pipeline)]
                self.pipeline,
                #[upgrade_or_panic]
                move |tee_srcpad, _| {
                    // Get the parent of the tee source pad, i.e. the tee itself
                    let tee = tee_srcpad
                        .parent()
                        .and_then(|parent| parent.downcast::<Element>().ok())
                        .expect("Failed to get tee source pad parent");

                    // Unlink the tee source pad and then release it
                    let _ = tee_srcpad.unlink(&recorderbin_sinkpad);
                    tee.release_request_pad(tee_srcpad);

                    if !discard_buffered_data {
                        // Asynchronously send the end-of-stream event to the sinkpad as this might block for a
                        // while and our closure here might've been called from the main UI thread
                        let recorderbin_sinkpad = recorderbin_sinkpad.clone();
                        recorderbin.call_async(move |_| {
                            recorderbin_sinkpad.send_event(gstreamer::event::Eos::new());
                            debug!("Sent EOS event to recorderbin sinkpad");
                        });
                    } else {
                        Self::destroy_recorderbin(pipeline, recorderbin.clone());
                        debug!("Stopped recording.");
                    }

                    // Don't block the pad but remove the probe to let everything
                    // continue as normal
                    PadProbeReturn::Remove
                }
            ),
        );
    }

    pub fn is_recording(&self) -> bool {
        self.recorderbin.lock().unwrap().is_some()
    }

    pub fn recording_duration(&self) -> u64 {
        let recorderbin: &Option<Bin> = &self.recorderbin.lock().unwrap();
        if let Some(recorderbin) = recorderbin {
            let queue_srcpad = recorderbin
                .by_name("queue")
                .unwrap()
                .static_pad("src")
                .unwrap();

            let running_time = *recorderbin.current_running_time().unwrap_or_default();
            let offset = queue_srcpad.offset().unsigned_abs();

            trace!("Running time: {running_time}");
            trace!("offset: {offset}");

            if offset > running_time {
                warn!(
                    "Offset is larger than running time, unable to determine recording duration."
                );
                return 0;
            }

            // nanoseconds to seconds
            (running_time - offset) / 1_000_000_000
        } else {
            warn!("No recording active, unable to get recording duration.");
            0
        }
    }

    fn calculate_pipeline_offset(pipeline: &Pipeline) -> u64 {
        let clock_time = pipeline
            .clock()
            .expect("Could not get pipeline clock")
            .time();
        let base_time = pipeline
            .base_time()
            .expect("Could not get pipeline base time");

        *clock_time - *base_time
    }

    fn destroy_recorderbin(pipeline: Pipeline, recorderbin: Bin) {
        // Ignore if the bin was not in the pipeline anymore for whatever
        // reason. It's not a problem
        let _ = pipeline.remove(&recorderbin);

        if let Err(err) = recorderbin.set_state(gstreamer::State::Null) {
            warn!("Failed to stop recording: {err}");
        }
        debug!("Destroyed recorderbin.");
    }

    fn audiosink() -> String {
        let audiosink = if cfg!(target_os = "linux") {
            "pulsesink"
        } else if cfg!(target_os = "macos") {
            "osxaudiosink"
        } else if cfg!(target_os = "windows") {
            "wasapi2sink"
        } else {
            warn!("No native audiosink found. Shortwave will only work with limited functions.");
            "autoaudiosink"
        };

        audiosink.to_string()
    }

    fn parse_bus_message(
        pipeline: Pipeline,
        message: &gstreamer::Message,
        sender: Sender<GstreamerChange>,
        buffering_state: &Arc<Mutex<BufferingState>>,
        current_title: Arc<Mutex<String>>,
    ) {
        match message.view() {
            MessageView::Tag(tag) => {
                if let Some(t) = tag.tags().get::<gstreamer::tags::Title>() {
                    let new_title = Self::decode_icy_title(t.get());

                    // only send message if title really have changed.
                    let mut current_title_locked = current_title.lock().unwrap();
                    if *current_title_locked != new_title {
                        current_title_locked.clone_from(&new_title);
                        crate::utils::send(&sender, GstreamerChange::Title(new_title));
                    }
                }
            }
            MessageView::StateChanged(sc) => {
                // Only report the state change once the pipeline itself changed a state,
                // not whenever any of the internal elements does that.
                // https://gitlab.gnome.org/World/Shortwave/-/issues/528
                if message.src() == Some(pipeline.upcast_ref::<gstreamer::Object>()) {
                    let playback_state = match sc.current() {
                        gstreamer::State::Playing => SwPlaybackState::Playing,
                        gstreamer::State::Paused => SwPlaybackState::Playing,
                        gstreamer::State::Ready => SwPlaybackState::Loading,
                        _ => SwPlaybackState::Stopped,
                    };

                    crate::utils::send(&sender, GstreamerChange::PlaybackState(playback_state));
                }
            }
            MessageView::Buffering(buffering) => {
                let percent = buffering.percent();
                debug!("Buffering ({percent}%)");

                // Wait until buffering is complete before start/resume playing
                let mut buffering_state = buffering_state.lock().unwrap();
                if percent < 100 {
                    if !buffering_state.buffering {
                        buffering_state.buffering = true;
                        crate::utils::send(
                            &sender,
                            GstreamerChange::PlaybackState(SwPlaybackState::Loading),
                        );

                        if buffering_state.is_live == Some(false) {
                            debug!("Pausing pipeline because buffering started");
                            let tee = pipeline.by_name("tee").unwrap();
                            let sinkpad = tee.static_pad("sink").unwrap();
                            let probe_id = sinkpad
                                .add_probe(
                                    gstreamer::PadProbeType::BLOCK
                                        | gstreamer::PadProbeType::BUFFER
                                        | gstreamer::PadProbeType::BUFFER_LIST,
                                    |_pad, _info| {
                                        debug!("Pipeline blocked because of buffering");
                                        gstreamer::PadProbeReturn::Ok
                                    },
                                )
                                .unwrap();

                            buffering_state.buffering_probe = Some((sinkpad, probe_id));
                            let _ = pipeline.set_state(State::Paused);
                        }
                    }
                } else if buffering_state.buffering {
                    buffering_state.buffering = false;
                    crate::utils::send(
                        &sender,
                        GstreamerChange::PlaybackState(SwPlaybackState::Playing),
                    );

                    if buffering_state.is_live == Some(false) {
                        debug!("Resuming pipeline because buffering finished");
                        let _ = pipeline.set_state(State::Playing);
                        if let Some((pad, probe_id)) = buffering_state.buffering_probe.take() {
                            pad.remove_probe(probe_id);
                        }
                    }
                }
            }
            MessageView::Element(element) => {
                // Catch the end-of-stream messages from the filesink
                let structure = element.structure().unwrap();
                if structure.name() == "GstBinForwarded" {
                    let message: gstreamer::message::Message = structure.get("message").unwrap();
                    if let MessageView::Eos(_) = &message.view() {
                        // Get recorderbin from message
                        let recorderbin = match message
                            .src()
                            .and_then(|src| src.clone().downcast::<Bin>().ok())
                        {
                            Some(src) => src,
                            None => return,
                        };

                        // And then asynchronously remove it and set its state to Null
                        pipeline.call_async(move |pipeline| {
                            Self::destroy_recorderbin(pipeline.clone(), recorderbin);
                            debug!("Stopped recording.");
                        });
                    }
                }
            }
            MessageView::Error(err) => {
                let msg = err.error().to_string();
                if let Some(debug) = err.debug() {
                    warn!("Gstreamer Error: {msg} (debug {debug})");
                } else {
                    warn!("Gstreamer Error: {msg}");
                }
                crate::utils::send(
                    &sender,
                    GstreamerChange::PlaybackState(SwPlaybackState::Failure),
                );
                crate::utils::send(&sender, GstreamerChange::Failure(msg));
            }
            _ => (),
        };
    }

    fn decode_icy_title(title: &str) -> String {
        let mut bytes = Vec::with_capacity(title.len());
        for c in title.chars() {
            match u8::try_from(c as u32) {
                Ok(byte) => bytes.push(byte),
                Err(_) => return title.to_string(),
            }
        }

        let has_c1_controls = bytes.iter().any(|byte| (0x80..=0x9f).contains(byte));

        if !has_c1_controls && std::str::from_utf8(&bytes).is_ok() {
            return title.to_string();
        }

        let (decoded, _, had_errors) = SHIFT_JIS.decode(&bytes);
        if !had_errors
            && decoded
                .chars()
                .any(|c| matches!(c as u32, 0x3000..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF))
        {
            return decoded.into_owned();
        }

        WINDOWS_1252.decode(&bytes).0.into_owned()
    }
}
