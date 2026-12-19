use std::{io, time::Duration};

use crate::invalid;

/// Keep the port lock for this long after dropping DTR and closing Hybrid.
pub const HYBRID_TEARDOWN: Duration = Duration::from_millis(100);

macro_rules! capabilities {
    ($($(#[$doc:meta])* $variant:ident => ($probe:literal, $reply:literal)),+ $(,)?) => {
        /// Versioned capability advertised as an exact CDC reply token.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[non_exhaustive]
        pub enum Capability { $($(#[$doc])* $variant),+ }

        impl Capability {
            /// CDC command that queries this capability, without a trailing newline.
            pub const fn probe(self) -> &'static str {
                match self { $(Self::$variant => $probe),+ }
            }

            /// Exact versioned token advertised by the firmware.
            pub const fn name(self) -> &'static str {
                match self { $(Self::$variant => $reply),+ }
            }

            /// Expected reply bytes, excluding the line terminator.
            pub const fn reply(self) -> &'static [u8] {
                self.name().as_bytes()
            }

            /// Unknown versions and non-capability replies return `None`.
            pub fn parse(reply: &[u8]) -> Option<Self> {
                [$(Self::$variant),+].into_iter().find(|cap| cap.reply() == reply)
            }
        }
    };
}

capabilities! {
    /// Sample list reads (`LIST`).
    List => ("PING", "AKAI-LIST-1"),
    /// Sample header and memory reads (`SDAT` and `STAT`).
    Info => ("INFOCAPS", "AKAI-INFO-1"),
    /// Program list, Program header and Keygroup header reads.
    Program => ("READCAPS", "AKAI-PROGRAM-1"),
    /// Bulk PCM window reads (`BPCM`).
    BulkRead => ("BULKREADCAPS", "AKAI-BULK-READ-1"),
    /// Sample Dump Standard (SDS) PCM window reads (`PCM`).
    Pcm => ("PCMCAPS", "AKAI-PCM-1"),
    /// In-band transfer cancellation (`CANCEL`).
    TransferCancel => ("CANCELCAPS", "AKAI-TRANSFER-CANCEL-1"),
    /// Timed bulk PCM window reads (`BPSRT`).
    TimedStream => ("BPSRTCAPS", "AKAI-BULK-STREAM-TIMED-1"),
    /// Hybrid PCM upload using `SCP1WRITE` from CDC text mode.
    Scp1Write => ("SCP1WRITECAPS", "SCP1WRITE-1"),
    /// Version 1 of the bulk sample upload protocol.
    BulkUpload1 => ("BULKUPLOADCAPS", "AKAI-BULK-UPLOAD-1"),
    /// Version 2 of the bulk sample upload protocol.
    BulkUpload2 => ("BULKUPLOADCAPS", "AKAI-BULK-UPLOAD-2"),
    /// Version 3 of bulk sample upload (`BHDR`, `BNHD`, `BDAT`).
    BulkUpload3 => ("BULKUPLOADCAPS", "AKAI-BULK-UPLOAD-3"),
    /// Binary payload framing for bulk PCM reads and uploads.
    BulkBinary => ("BULKBCAPS", "AKAI-BULK-BINARY-1"),
    /// Bulk PCM streaming with 8 KiB sampler windows and 2 KiB SCSI data commands.
    BulkStream => ("BPSRCAPS", "AKAI-BULK-STREAM-1"),
    /// Bulk PCM streaming with 8 KiB sampler windows and 4 KiB SCSI data commands.
    BulkStream4k => ("BPSR4CAPS", "AKAI-BULK-STREAM-4K-1"),
    /// Bulk PCM streaming with 16 KiB sampler windows and 4 KiB SCSI data commands.
    BulkStreamWide => ("BPSRWCAPS", "AKAI-BULK-STREAM-WIDE-1"),
    /// Version 1 of the SDS upload protocol.
    Sds1 => ("CAPS", "SDS-1"),
    /// Version 2 of SDS upload (`HDR` and `DAT`).
    Sds2 => ("CAPS", "SDS-2"),
    /// Sample playback-bound edits (`TSET`).
    Trim => ("TRIMCAPS", "AKAI-TRIM-1"),
    /// Sample loop edits (`SSET`).
    Loop => ("LOOPCAPS", "AKAI-LOOP-1"),
    /// Clearing sample loop 1 (`CSET`).
    ClearLoop => ("CLEARCAPS", "AKAI-LOOP-CLEAR-1"),
    /// Trim and loop commands also accept XL stereo-tagged headers.
    LoopPair => ("LOOPPAIRCAPS", "AKAI-LOOP-PAIR-1"),
    /// Extended sample header edits (`XSET`).
    SampleEdit => ("XSETCAPS", "AKAI-SAMPLE-EDIT-1"),
    /// Resident sample deletion (`SDEL`).
    SampleDelete => ("DELCAPS", "AKAI-SDEL-1"),
    /// Resident sample renaming (`SREN`).
    SampleRename => ("SRENCAPS", "AKAI-SREN-1"),
    /// Stereo pairing edits that change only the `SSPAIR` pointers.
    StereoPointers1 => ("SPTRCAPS", "AKAI-SPTR-1"),
    /// Stereo pairing edits that update both `SSPAIR` pointers and type tags.
    StereoPointers2 => ("SPTRCAPS", "AKAI-SPTR-2"),
    /// Sampler hardware status reads (`HWSTAT`).
    Hardware => ("HWCAPS", "AKAI-HARDWARE-1"),
    /// Global settings reads (`GDAT`).
    GlobalRead => ("GDATCAPS", "AKAI-GLOBAL-READ-1"),
    /// Guarded Global settings edits (`GSET`).
    GlobalWrite => ("GSETCAPS", "AKAI-GLOBAL-WRITE-1"),
    /// Multi header and Part reads (`MDAT`).
    MultiRead => ("MULTICAPS", "AKAI-MULTI-READ-1"),
    /// Multi and Part field edits (`MSET`).
    MultiWrite => ("MSETCAPS", "AKAI-MULTI-WRITE-1"),
    /// Additional `MSET` fields for Part output and effects routing.
    MultiRouting => ("MROUTCAPS", "AKAI-MULTI-ROUTING-1"),
    /// Additional `MSET` fields for Part transpose and fine tune.
    MultiPitch => ("MPITCAPS", "AKAI-MULTI-PITCH-1"),
    /// Multi header effects index edits via `MSET`.
    MultiFx => ("MFXCAPS", "AKAI-MULTI-FX-1"),
    /// Multi Part Program assignment via MIDI Program Change (`MASG`).
    MultiAssign => ("MASGCAPS", "AKAI-MULTI-ASSIGN-1"),
    /// Program creation support (`PNEW` and `KNEW`).
    ProgramCreate => ("PNEWCAPS", "AKAI-PNAME-NEW-1"),
    /// Resident Program renaming (`PREN`).
    ProgramRename => ("PRENCAPS", "AKAI-PREN-1"),
    /// Resident Program deletion (`PDEL`).
    ProgramDelete => ("PDELCAPS", "AKAI-PDEL-1"),
    /// Version 2 of guarded Program header edits (`PSET`).
    ProgramWrite2 => ("PSETCAPS2", "AKAI-PSET-2"),
    /// Appending an empty Keygroup to a Program (`KADD`).
    KeygroupAdd => ("KADDCAPS", "AKAI-KADD-1"),
    /// Deleting a Keygroup from a Program (`KDEL`).
    KeygroupDelete => ("KDELCAPS", "AKAI-KDEL-1"),
    /// Version 2 of guarded Keygroup header edits (`KSET`).
    KeygroupWrite2 => ("KSETCAPS", "AKAI-KSET-2"),
    /// Version 2 of the sampler bulk-transfer probe (`BULK`).
    BulkProbe2 => ("BULKCAPS", "AKAI-BULK-PROBE-2"),
}

impl std::fmt::Display for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Build information reported by the BlueSCSI firmware over CDC.
#[derive(Debug, PartialEq, Eq)]
pub struct FirmwareVersion {
    /// AKAI firmware version, falling back to the general firmware version if supplied.
    pub version: Option<String>,
    /// AKAI patch identifier, present only when reported as 40 hexadecimal digits.
    pub patch_id: Option<String>,
}

impl FirmwareVersion {
    /// CDC command for requesting build information, without a trailing newline.
    pub const QUERY: &'static str = "FWVER";
    /// `None` is an explicit rejection of FWVER by older firmware.
    pub fn parse(reply: &[u8]) -> io::Result<Option<Self>> {
        if reply == b"ERR invalid-command" {
            return Ok(None);
        }
        let info = reply
            .strip_prefix(b"OK ")
            .and_then(|json| serde_json::from_slice::<serde_json::Value>(json).ok())
            .filter(serde_json::Value::is_object)
            .ok_or_else(|| invalid("unexpected FWVER reply"))?;
        Ok(Some(Self {
            version: info["akai_firmware_version"]
                .as_str()
                .or_else(|| info["firmware_version"].as_str())
                .map(str::to_owned),
            patch_id: info["akai_patch_id"]
                .as_str()
                .filter(|id| id.len() == 40 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .map(str::to_owned),
        }))
    }

    /// Return `Some(false)` for a known incompatible build; otherwise unknown.
    pub fn supports_modepage(&self) -> Option<bool> {
        self.patch_id
            .as_deref()
            .filter(|id| id.eq_ignore_ascii_case("2a803c80eebfc3feedf5d81ca4ea3e9fed0b3818"))
            .map(|_| false)
    }
}

/// Tracks acknowledged command boundaries and possible RAM changes for a CDC upload.
#[derive(Default)]
pub struct UploadSession {
    ram_may_have_changed: bool,
    active: bool,
    in_flight: bool,
}

/// Sampler state reported after cancelling or discarding an upload result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CancelOutcome {
    /// Whether an upload header command may already have modified sampler RAM.
    pub ram_may_have_changed: bool,
}

/// Cancellation disposition at a synchronized CDC upload boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadBoundary {
    /// No cancellation is needed at this boundary.
    Continue,
    /// A cancellation was requested and can be handled at this boundary.
    Cancel,
    /// The firmware returned `DONE`; the upload is already closed.
    Completed,
}

impl UploadSession {
    /// Cancellation command for an exchange that supplies its own framing.
    pub const CANCEL_COMMAND: &'static str = "CANCEL";
    /// Complete newline-terminated cancellation command for a raw CDC stream.
    pub const CANCEL_LINE: &'static [u8] = b"CANCEL\n";

    /// Query cancellation support. A firmware `ERR` reply returns `Ok(false)`;
    /// transport failures and unexpected replies are errors.
    pub fn probe(mut exchange: impl FnMut(&str) -> io::Result<Vec<u8>>) -> io::Result<bool> {
        let reply = exchange(Capability::TransferCancel.probe())?;
        if reply == Capability::TransferCancel.reply() {
            Ok(true)
        } else if reply.starts_with(b"ERR ") {
            Ok(false)
        } else {
            Err(invalid("Unexpected CANCELCAPS response from BlueSCSI"))
        }
    }

    /// Validate the trailing CANCEL response after draining an interrupted PCM read.
    pub fn cancel_reply(reply: &[u8]) -> io::Result<()> {
        match reply {
            b"OK CANCELLED" | b"OK IDLE" => Ok(()),
            _ => Err(invalid(format!(
                "CANCEL: {}. Inspect Akai before trying another transfer.",
                String::from_utf8_lossy(&reply[..reply.len().min(120)])
            ))),
        }
    }

    /// Call before sending a command, since even a missing ACK can leave changed RAM.
    pub fn begin_command(&mut self, command: &str) {
        self.in_flight = true;
        if matches!(verb(command), "HDR" | "BHDR" | "BNHD") {
            self.ram_may_have_changed = true;
            self.active = true;
        }
    }

    /// Discard a result after an uninterruptible readback without sending CANCEL.
    pub fn outcome(&self) -> CancelOutcome {
        CancelOutcome {
            ram_may_have_changed: self.ram_may_have_changed,
        }
    }

    /// Called after a complete reply; never call after an I/O or framing error.
    pub fn after_reply(
        &mut self,
        command: &str,
        reply: &[u8],
        cancel_requested: bool,
    ) -> UploadBoundary {
        self.in_flight = false;
        if !matches!(verb(command), "HDR" | "DAT" | "BHDR" | "BNHD" | "BDAT") {
            UploadBoundary::Continue
        } else if reply == b"DONE" {
            self.active = false;
            UploadBoundary::Completed
        } else if cancel_requested {
            UploadBoundary::Cancel
        } else {
            UploadBoundary::Continue
        }
    }

    /// Cancel at a synchronized boundary. Only an open upload needs a wire CANCEL.
    pub fn cancel(
        &mut self,
        mut exchange: impl FnMut(&str) -> io::Result<Vec<u8>>,
    ) -> io::Result<CancelOutcome> {
        if self.in_flight {
            return Err(invalid(
                "Cannot cancel before the current CDC reply is complete",
            ));
        }
        if self.active {
            self.in_flight = true;
            Self::cancel_reply(&exchange(Self::CANCEL_COMMAND)?)?;
            self.in_flight = false;
            self.active = false;
        }
        Ok(self.outcome())
    }
}

fn verb(command: &str) -> &str {
    command.split_once(' ').map_or(command, |(verb, _)| verb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_cancel_only_sends_at_an_open_synchronized_boundary() {
        let unexpected = |_: &str| panic!("must not send CANCEL");
        let mut upload = UploadSession::default();
        assert_eq!(upload.cancel(unexpected).unwrap(), CancelOutcome::default());

        upload.begin_command("BNHD 00");
        assert!(upload.cancel(unexpected).is_err());
        assert!(upload.outcome().ram_may_have_changed);
        assert_eq!(
            upload.after_reply("BNHD 00", b"ACK", true),
            UploadBoundary::Cancel
        );
        assert!(
            upload
                .cancel(|command| {
                    assert_eq!(command, "CANCEL");
                    Ok(b"OK CANCELLED".to_vec())
                })
                .unwrap()
                .ram_may_have_changed
        );

        upload.begin_command("BHDR 01");
        assert_eq!(
            upload.after_reply("BHDR 01", b"DONE", true),
            UploadBoundary::Completed
        );
        upload.begin_command("SDAT 0001");
        assert!(upload.cancel(unexpected).is_err());
        assert_eq!(
            upload.after_reply("SDAT 0001", b"OK ...", true),
            UploadBoundary::Continue
        );
        assert!(upload.cancel(unexpected).unwrap().ram_may_have_changed);
    }
}
