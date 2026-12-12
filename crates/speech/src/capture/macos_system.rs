//! macOS 14.2+ CoreAudio Process Tap for bot-free system audio capture (Zoom/Meet/Teams/etc.)
//! without requiring Screen Recording permission—only `NSAudioCaptureUsageDescription`.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::bail;
use objc2::AnyThread;
use objc2_core_audio::{
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap,
    AudioHardwareDestroyAggregateDevice, AudioHardwareDestroyProcessTap, AudioObjectGetPropertyData,
    AudioObjectID, AudioObjectPropertyAddress, CATapDescription, CATapMuteBehavior,
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey,
    kAudioAggregateDeviceUIDKey, kAudioDevicePropertyNominalSampleRate,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
    kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, Type};
use objc2_foundation::{NSArray, NSNumber};
use tokio::sync::mpsc;

use super::{CaptureMeters, CapturedChunk, chunk_rms};
use crate::decode::{StreamingLinearResampler, TARGET_SAMPLE_RATE};
use crate::engine::SpeakerChannel;

struct TapContext {
    resampler: Mutex<StreamingLinearResampler>,
    stop_flag: Arc<AtomicBool>,
    meters: Arc<CaptureMeters>,
    tx: mpsc::UnboundedSender<CapturedChunk>,
}

pub struct MacSystemCapture {
    tap_id: AudioObjectID,
    aggregate_device_id: AudioObjectID,
    io_proc_id: AudioDeviceIOProcID,
    ctx_ptr: *mut TapContext,
    meters: Arc<CaptureMeters>,
}

// CoreAudio object IDs + our heap-allocated TapContext are torn down deterministically on Drop.
unsafe impl Send for MacSystemCapture {}

impl MacSystemCapture {
    pub fn start(
        tx: mpsc::UnboundedSender<CapturedChunk>,
        stop_flag: Arc<AtomicBool>,
        meters: Arc<CaptureMeters>,
    ) -> anyhow::Result<Self> {
        unsafe {
            let empty_excludes: objc2::rc::Retained<NSArray<NSNumber>> = NSArray::new();
            let tap_desc = CATapDescription::initMonoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &empty_excludes,
            );
            tap_desc.setMuteBehavior(CATapMuteBehavior::Unmuted);
            tap_desc.setPrivate(true);

            let mut tap_id: AudioObjectID = 0;
            let status = AudioHardwareCreateProcessTap(Some(&tap_desc), &mut tap_id);
            if status != 0 || tap_id == 0 {
                bail!(
                    "CoreAudio process tap failed (OSStatus {status}). Grant System Audio Recording permission in System Settings → Privacy & Security (requires macOS 14.2+)."
                );
            }

            let tap_uuid_str = tap_desc.UUID().UUIDString().to_string();
            let agg_uid = format!(
                "me.aagedal.AgentSuperviser.tap.{}.{tap_uuid_str}",
                std::process::id()
            );

            let dict = build_aggregate_device_dict(&agg_uid, &tap_uuid_str);
            let mut aggregate_device_id: AudioObjectID = 0;
            let agg_status = AudioHardwareCreateAggregateDevice(
                &dict,
                NonNull::from(&mut aggregate_device_id),
            );
            if agg_status != 0 || aggregate_device_id == 0 {
                let _ = AudioHardwareDestroyProcessTap(tap_id);
                bail!(
                    "Could not create CoreAudio aggregate tap device (OSStatus {agg_status})."
                );
            }

            let sample_rate = query_nominal_sample_rate(aggregate_device_id).unwrap_or(48_000);

            let ctx = Box::new(TapContext {
                resampler: Mutex::new(StreamingLinearResampler::new(
                    sample_rate,
                    TARGET_SAMPLE_RATE,
                )),
                stop_flag,
                meters: meters.clone(),
                tx,
            });
            let ctx_ptr = Box::into_raw(ctx);

            let mut io_proc_id: AudioDeviceIOProcID = None;
            let io_status = AudioDeviceCreateIOProcID(
                aggregate_device_id,
                Some(coreaudio_tap_io_proc),
                ctx_ptr.cast::<c_void>(),
                NonNull::from(&mut io_proc_id),
            );
            if io_status != 0 || io_proc_id.is_none() {
                drop(Box::from_raw(ctx_ptr));
                let _ = AudioHardwareDestroyAggregateDevice(aggregate_device_id);
                let _ = AudioHardwareDestroyProcessTap(tap_id);
                bail!("Could not attach CoreAudio IO proc to tap device (OSStatus {io_status}).");
            }

            let start_status = AudioDeviceStart(aggregate_device_id, io_proc_id);
            if start_status != 0 {
                let _ = AudioDeviceDestroyIOProcID(aggregate_device_id, io_proc_id);
                drop(Box::from_raw(ctx_ptr));
                let _ = AudioHardwareDestroyAggregateDevice(aggregate_device_id);
                let _ = AudioHardwareDestroyProcessTap(tap_id);
                bail!(
                    "Could not start system audio tap (OSStatus {start_status}). Check System Audio Recording permission in System Settings."
                );
            }

            Ok(Self {
                tap_id,
                aggregate_device_id,
                io_proc_id,
                ctx_ptr,
                meters,
            })
        }
    }
}

impl Drop for MacSystemCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = AudioDeviceStop(self.aggregate_device_id, self.io_proc_id);
            let _ = AudioDeviceDestroyIOProcID(self.aggregate_device_id, self.io_proc_id);
            let _ = AudioHardwareDestroyAggregateDevice(self.aggregate_device_id);
            let _ = AudioHardwareDestroyProcessTap(self.tap_id);
            if !self.ctx_ptr.is_null() {
                drop(Box::from_raw(self.ctx_ptr));
                self.ctx_ptr = std::ptr::null_mut();
            }
        }
        self.meters.set(SpeakerChannel::Other, 0.0);
    }
}

unsafe extern "C-unwind" fn coreaudio_tap_io_proc(
    _in_device: AudioObjectID,
    _in_now: NonNull<AudioTimeStamp>,
    in_input_data: NonNull<AudioBufferList>,
    _in_input_time: NonNull<AudioTimeStamp>,
    _out_output_data: NonNull<AudioBufferList>,
    _in_output_time: NonNull<AudioTimeStamp>,
    in_client_data: *mut c_void,
) -> i32 {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if in_client_data.is_null() {
            return;
        }
        let ctx = unsafe { &*(in_client_data as *const TapContext) };
        if ctx.stop_flag.load(Ordering::Relaxed) {
            return;
        }

        let list = unsafe { in_input_data.as_ref() };
        if list.mNumberBuffers == 0 {
            return;
        }

        let buf = list.mBuffers[0];
        if buf.mData.is_null() || buf.mDataByteSize == 0 {
            return;
        }
        if !(buf.mData as usize).is_multiple_of(std::mem::align_of::<f32>()) {
            return;
        }

        let float_count = (buf.mDataByteSize as usize) / std::mem::size_of::<f32>();
        if float_count == 0 {
            return;
        }
        let raw = unsafe { std::slice::from_raw_parts(buf.mData as *const f32, float_count) };
        let channels = (buf.mNumberChannels as usize).max(1);
        let mono = if channels == 1 {
            raw.to_vec()
        } else {
            crate::decode::downmix_interleaved_to_mono(raw, channels)
        };

        let resampled = ctx
            .resampler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process(&mono);
        if resampled.is_empty() {
            return;
        }
        ctx.meters.set(SpeakerChannel::Other, chunk_rms(&resampled));
        let _ = ctx.tx.send(CapturedChunk {
            channel: SpeakerChannel::Other,
            samples_16k: resampled,
        });
    }));
    0
}

fn query_nominal_sample_rate(device_id: AudioObjectID) -> Option<u32> {
    let mut addr = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyNominalSampleRate,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut rate: f64 = 0.0;
    let mut size = std::mem::size_of::<f64>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            NonNull::from(&mut addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut rate).cast::<c_void>(),
        )
    };
    if status == 0 && (8_000.0..=384_000.0).contains(&rate) {
        Some(rate.round() as u32)
    } else {
        None
    }
}

fn build_aggregate_device_dict(
    agg_uid: &str,
    tap_uuid: &str,
) -> CFRetained<CFDictionary> {
    let sub_tap_uid_key = CFString::from_str(kAudioSubTapUIDKey.to_str().unwrap_or("uid"));
    let sub_tap_drift_key =
        CFString::from_str(kAudioSubTapDriftCompensationKey.to_str().unwrap_or("drift"));
    let sub_tap_uid_val = CFString::from_str(tap_uuid);
    let one = CFNumber::new_i32(1);

    let sub_tap_dict: CFRetained<CFDictionary<CFString, objc2_core_foundation::CFType>> =
        CFDictionary::from_slices(
            &[&*sub_tap_uid_key, &*sub_tap_drift_key],
            &[sub_tap_uid_val.as_ref(), one.as_ref()],
        );
    let tap_list: CFRetained<CFArray<CFDictionary<CFString, objc2_core_foundation::CFType>>> =
        CFArray::from_retained_objects(&[sub_tap_dict]);

    let name_key = CFString::from_str(kAudioAggregateDeviceNameKey.to_str().unwrap_or("name"));
    let uid_key = CFString::from_str(kAudioAggregateDeviceUIDKey.to_str().unwrap_or("uid"));
    let private_key =
        CFString::from_str(kAudioAggregateDeviceIsPrivateKey.to_str().unwrap_or("private"));
    let tap_list_key =
        CFString::from_str(kAudioAggregateDeviceTapListKey.to_str().unwrap_or("taps"));
    let auto_start_key = CFString::from_str(
        kAudioAggregateDeviceTapAutoStartKey
            .to_str()
            .unwrap_or("tapautostart"),
    );

    let name_val = CFString::from_str("Agent Superviser System Tap");
    let uid_val = CFString::from_str(agg_uid);

    let dict: CFRetained<CFDictionary<CFString, objc2_core_foundation::CFType>> =
        CFDictionary::from_slices(
            &[
                &*name_key,
                &*uid_key,
                &*private_key,
                &*tap_list_key,
                &*auto_start_key,
            ],
            &[
                name_val.as_ref(),
                uid_val.as_ref(),
                one.as_ref(),
                tap_list.as_ref(),
                one.as_ref(),
            ],
        );
    dict.as_opaque().retain()
}
