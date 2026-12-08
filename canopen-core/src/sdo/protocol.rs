/// SDO abort codes (CiA 301 Table 22).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum AbortCode {
    ToggleBitNotAlternated = 0x0503_0000,
    SdoProtocolTimeout = 0x0504_0000,
    InvalidCommandSpecifier = 0x0504_0001,
    InvalidBlockSize = 0x0504_0002,
    InvalidSequenceNumber = 0x0504_0003,
    CrcError = 0x0504_0004,
    OutOfMemory = 0x0504_0005,
    UnsupportedAccess = 0x0601_0000,
    WriteOnlyObject = 0x0601_0001,
    ReadOnlyObject = 0x0601_0002,
    ObjectNotFound = 0x0602_0000,
    ObjectCannotBeMapped = 0x0604_0041,
    PdoLengthExceeded = 0x0604_0042,
    ParameterIncompatibility = 0x0604_0043,
    GeneralInternalIncompatibility = 0x0604_0047,
    HardwareError = 0x0606_0000,
    /// Data type does not match, length of service parameter does not match.
    DataTypeMismatch = 0x0607_0010,
    /// Data type does not match, length of service parameter too high.
    LengthTooHigh = 0x0607_0012,
    /// Data type does not match, length of service parameter too low.
    LengthTooLow = 0x0607_0013,
    SubindexNotFound = 0x0609_0011,
    ValueRangeExceeded = 0x0609_0030,
    ValueTooHigh = 0x0609_0031,
    ValueTooLow = 0x0609_0032,
    MaxLessThanMin = 0x0609_0036,
    ResourceNotAvailable = 0x060A_0023,
    GeneralError = 0x0800_0000,
    DataTransferError = 0x0800_0020,
    DataTransferLocalControl = 0x0800_0021,
    DataTransferDeviceState = 0x0800_0022,
    OdGenerationFailed = 0x0800_0023,
    NoDataAvailable = 0x0800_0024,
}

impl AbortCode {
    pub const fn to_u32(self) -> u32 {
        self as u32
    }

    pub fn to_le_bytes(self) -> [u8; 4] {
        (self as u32).to_le_bytes()
    }

    /// Decode a standard CiA 301 SDO abort code.
    pub const fn from_u32(code: u32) -> Option<Self> {
        Some(match code {
            0x0503_0000 => Self::ToggleBitNotAlternated,
            0x0504_0000 => Self::SdoProtocolTimeout,
            0x0504_0001 => Self::InvalidCommandSpecifier,
            0x0504_0002 => Self::InvalidBlockSize,
            0x0504_0003 => Self::InvalidSequenceNumber,
            0x0504_0004 => Self::CrcError,
            0x0504_0005 => Self::OutOfMemory,
            0x0601_0000 => Self::UnsupportedAccess,
            0x0601_0001 => Self::WriteOnlyObject,
            0x0601_0002 => Self::ReadOnlyObject,
            0x0602_0000 => Self::ObjectNotFound,
            0x0604_0041 => Self::ObjectCannotBeMapped,
            0x0604_0042 => Self::PdoLengthExceeded,
            0x0604_0043 => Self::ParameterIncompatibility,
            0x0604_0047 => Self::GeneralInternalIncompatibility,
            0x0606_0000 => Self::HardwareError,
            0x0607_0010 => Self::DataTypeMismatch,
            0x0607_0012 => Self::LengthTooHigh,
            0x0607_0013 => Self::LengthTooLow,
            0x0609_0011 => Self::SubindexNotFound,
            0x0609_0030 => Self::ValueRangeExceeded,
            0x0609_0031 => Self::ValueTooHigh,
            0x0609_0032 => Self::ValueTooLow,
            0x0609_0036 => Self::MaxLessThanMin,
            0x060A_0023 => Self::ResourceNotAvailable,
            0x0800_0000 => Self::GeneralError,
            0x0800_0020 => Self::DataTransferError,
            0x0800_0021 => Self::DataTransferLocalControl,
            0x0800_0022 => Self::DataTransferDeviceState,
            0x0800_0023 => Self::OdGenerationFailed,
            0x0800_0024 => Self::NoDataAvailable,
            _ => return None,
        })
    }
}

/// Raw SDO abort code preserved exactly as it appears on the wire.
///
/// CiA 301 defines standard values, but profiles and manufacturers may add
/// their own. Clients, gateways, and application validation hooks retain the
/// raw value; [`known`](Self::known) provides the typed standard-code view when
/// one exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdoAbort(u32);

impl SdoAbort {
    pub const UNSUPPORTED_ACCESS: Self = Self(AbortCode::UnsupportedAccess as u32);
    pub const WRITE_ONLY: Self = Self(AbortCode::WriteOnlyObject as u32);
    pub const READ_ONLY: Self = Self(AbortCode::ReadOnlyObject as u32);
    pub const OBJECT_DOES_NOT_EXIST: Self = Self(AbortCode::ObjectNotFound as u32);
    pub const SUBINDEX_NOT_FOUND: Self = Self(AbortCode::SubindexNotFound as u32);
    pub const DATA_TRANSFER_ERROR: Self = Self(AbortCode::DataTransferError as u32);
    pub const DATA_TRANSFER_DEVICE_STATE: Self = Self(AbortCode::DataTransferDeviceState as u32);
    pub const VALUE_RANGE_EXCEEDED: Self = Self(AbortCode::ValueRangeExceeded as u32);
    pub const GENERAL_ERROR: Self = Self(AbortCode::GeneralError as u32);

    /// Preserve an abort exactly as it appeared on the wire.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Return the unmodified 32-bit wire value.
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Decode the value when it is one of the standard CiA 301 abort codes.
    pub const fn known(self) -> Option<AbortCode> {
        AbortCode::from_u32(self.0)
    }
}

impl From<AbortCode> for SdoAbort {
    fn from(code: AbortCode) -> Self {
        Self(code.to_u32())
    }
}

impl core::fmt::Display for SdoAbort {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.known() {
            Some(known) => write!(f, "{known:?} (0x{:08X})", self.raw()),
            None => write!(f, "0x{:08X}", self.raw()),
        }
    }
}

/// Client Command Specifier (CCS) - upper 3 bits of byte 0 in client→server SDO frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ccs {
    /// Initiate download (write) request
    InitiateDownload = 1,
    /// Download segment
    DownloadSegment = 0,
    /// Initiate upload (read) request
    InitiateUpload = 2,
    /// Upload segment
    UploadSegment = 3,
    /// Abort transfer
    AbortTransfer = 4,
    /// Block upload (client initiates)
    BlockUpload = 5,
    /// Block download (client initiates)
    BlockDownload = 6,
}

/// Server Command Specifier (SCS) - upper 3 bits of byte 0 in server→client SDO frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scs {
    /// Initiate download response
    InitiateDownloadResponse = 3,
    /// Download segment response
    DownloadSegmentResponse = 1,
    /// Initiate upload response
    InitiateUploadResponse = 2,
    /// Upload segment response
    UploadSegmentResponse = 0,
    /// Abort transfer
    AbortTransfer = 4,
}

/// Extract the command specifier (upper 3 bits) from SDO byte 0.
pub const fn command_specifier(byte0: u8) -> u8 {
    (byte0 >> 5) & 0x07
}

/// Encode an SDO abort frame.
#[inline]
pub fn encode_abort(index: u16, subindex: u8, code: AbortCode) -> [u8; 8] {
    encode_sdo_abort(index, subindex, code.into())
}

/// Encode an SDO abort frame from a raw-preserving abort code.
#[inline(never)]
pub fn encode_sdo_abort(index: u16, subindex: u8, code: SdoAbort) -> [u8; 8] {
    let mut data = [0u8; 8];
    data[0] = (Scs::AbortTransfer as u8) << 5; // 0x80
    data[1] = (index & 0xFF) as u8;
    data[2] = (index >> 8) as u8;
    data[3] = subindex;
    let abort_bytes = code.raw().to_le_bytes();
    data[4..8].copy_from_slice(&abort_bytes);
    data
}

/// Encode an initiate upload response (expedited, 1–4 bytes).
pub fn encode_upload_response_expedited(index: u16, subindex: u8, value: &[u8]) -> Option<[u8; 8]> {
    if value.is_empty() || value.len() > 4 {
        return None;
    }
    let n = 4 - value.len();
    let mut data = [0u8; 8];
    // SCS=2, n=unused bytes, e=1 (expedited), s=1 (size indicated)
    data[0] = (Scs::InitiateUploadResponse as u8) << 5 | (n as u8) << 2 | 0x02 | 0x01;
    data[1] = (index & 0xFF) as u8;
    data[2] = (index >> 8) as u8;
    data[3] = subindex;
    data[4..4 + value.len()].copy_from_slice(value);
    Some(data)
}

/// Encode an initiate upload response for segmented transfer (size indicated).
pub fn encode_upload_response_segmented(index: u16, subindex: u8, total_size: u32) -> [u8; 8] {
    let mut data = [0u8; 8];
    // SCS=2, e=0, s=1 (size indicated)
    data[0] = (Scs::InitiateUploadResponse as u8) << 5 | 0x01;
    data[1] = (index & 0xFF) as u8;
    data[2] = (index >> 8) as u8;
    data[3] = subindex;
    data[4..8].copy_from_slice(&total_size.to_le_bytes());
    data
}

/// Encode an upload segment response, or return None for more than 7 bytes.
pub fn encode_upload_segment_response(
    toggle: bool,
    segment_data: &[u8],
    last: bool,
) -> Option<[u8; 8]> {
    let n = 7usize.checked_sub(segment_data.len())?;
    let mut data = [0u8; 8];
    data[0] = (Scs::UploadSegmentResponse as u8) << 5
        | if toggle { 0x10 } else { 0 }
        | (n as u8) << 1
        | if last { 0x01 } else { 0 };
    data[1..1 + segment_data.len()].copy_from_slice(segment_data);
    Some(data)
}

/// Encode an initiate download response.
pub fn encode_download_response(index: u16, subindex: u8) -> [u8; 8] {
    let mut data = [0u8; 8];
    data[0] = (Scs::InitiateDownloadResponse as u8) << 5;
    data[1] = (index & 0xFF) as u8;
    data[2] = (index >> 8) as u8;
    data[3] = subindex;
    data
}

/// Encode a download segment response.
pub fn encode_download_segment_response(toggle: bool) -> [u8; 8] {
    let mut data = [0u8; 8];
    data[0] = (Scs::DownloadSegmentResponse as u8) << 5 | if toggle { 0x10 } else { 0 };
    data
}

/// Parse index and subindex from SDO frame bytes 1-3.
pub const fn parse_index_sub(data: &[u8; 8]) -> (u16, u8) {
    let index = data[1] as u16 | (data[2] as u16) << 8;
    let subindex = data[3];
    (index, subindex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abort_frame_encoding() {
        let data = encode_abort(0x1000, 0, AbortCode::ObjectNotFound);
        assert_eq!(data[0], 0x80); // CCS/SCS = 4
        assert_eq!(data[1], 0x00); // index low
        assert_eq!(data[2], 0x10); // index high
        assert_eq!(data[3], 0x00); // subindex
        let code = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        assert_eq!(code, 0x0602_0000);
    }

    #[test]
    fn raw_abort_frame_encoding_preserves_unknown_code() {
        let data = encode_sdo_abort(0x2000, 1, SdoAbort::new(0x0F00_0042));
        assert_eq!(
            u32::from_le_bytes(data[4..8].try_into().unwrap()),
            0x0F00_0042
        );
    }

    #[test]
    fn sdo_abort_preserves_raw_and_decodes_known_codes() {
        let known = SdoAbort::new(AbortCode::CrcError.to_u32());
        assert_eq!(known.raw(), 0x0504_0004);
        assert_eq!(known.known(), Some(AbortCode::CrcError));

        let manufacturer_specific = SdoAbort::new(0x0F00_0042);
        assert_eq!(manufacturer_specific.raw(), 0x0F00_0042);
        assert_eq!(manufacturer_specific.known(), None);
    }

    #[test]
    fn expedited_upload_response() {
        let data = encode_upload_response_expedited(0x1000, 0, &[0x91, 0x01, 0x00, 0x00]).unwrap();
        let cs = command_specifier(data[0]);
        assert_eq!(cs, Scs::InitiateUploadResponse as u8);
        // e=1, s=1, n=0 (4 bytes used)
        assert_eq!(data[0] & 0x03, 0x03); // e=1, s=1
        assert_eq!((data[0] >> 2) & 0x03, 0); // n=0
        assert_eq!(data[4], 0x91);
    }

    #[test]
    fn segmented_upload_response() {
        let data = encode_upload_response_segmented(0x2000, 1, 100);
        let cs = command_specifier(data[0]);
        assert_eq!(cs, Scs::InitiateUploadResponse as u8);
        assert_eq!(data[0] & 0x02, 0); // e=0
        assert_eq!(data[0] & 0x01, 1); // s=1
        let size = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        assert_eq!(size, 100);
    }
}
