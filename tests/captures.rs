//! Decoder tests against the raw captures taken on this board.
//!
//! Every byte string below is copied from
//! `docs/research/26-me-node-manager-temperature.md`, which records the live
//! `busctl call ... sendRequest` output. If a decoder change breaks these,
//! the change does not match the hardware.

use oem_daemon::nm::{
    decode_msr_1a2, decode_temperature, encode_get_fw_capabilities, encode_msr_read, CpuReading,
    DimmAddress, DimmReading, TempRequest,
};

/// `DEh`, payload after the IANA echo:
/// `04 44 50 00 | 02 | 88 00 | 01 | 0f | 03`
const DEH_REPLY: [u8; 13] = [
    0x57, 0x01, 0x00, 0x04, 0x44, 0x50, 0x00, 0x02, 0x88, 0x00, 0x01, 0x0f, 0x03,
];

fn dimm(cpu: u8, channel: u8, dimm: u8) -> DimmAddress {
    DimmAddress { cpu, channel, dimm }
}

#[test]
fn deh_request_matches_the_capture() {
    assert_eq!(
        encode_get_fw_capabilities(),
        vec![0x57, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x20, 0x00, 0x3f]
    );
}

#[test]
fn deh_says_the_peci_proxy_is_enabled() {
    let payload = &DEH_REPLY[3..];
    assert_eq!(payload[8], 0x0f);
    assert!(oem_daemon::nm::peci_proxy_supported_and_enabled(payload));
    assert_eq!(
        oem_daemon::nm::decode_fw_version(payload),
        Some(oem_daemon::nm::MeVersion {
            major: 4,
            minor: 68,
            build: 80,
            patch: 0
        })
    );
}

#[test]
fn deh_without_the_peci_bits_is_rejected() {
    // PMBus enabled, PECI unsupported.
    let mut payload = DEH_REPLY[3..].to_vec();
    payload[8] = 0x0c;
    assert!(!oem_daemon::nm::peci_proxy_supported_and_enabled(&payload));

    // Too short to carry the proxy byte.
    assert!(!oem_daemon::nm::peci_proxy_supported_and_enabled(
        &payload[..8]
    ));
}

#[test]
fn four_b_request_matches_the_capture() {
    // sendRequest(1, 0x2e, 0, 0x4b, 57 01 00 01 00 10 00 00 00 00 00 00)
    let request = TempRequest::new([0], [dimm(0, 3, 0)]).unwrap();
    assert_eq!(
        request.encode(),
        vec![0x57, 0x01, 0x00, 0x01, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
    );
}

#[test]
fn four_b_cpu_and_dimm_capture_decodes() {
    // cc=0, 57 01 00 | 32 1f -> CPU0 margin 50, DIMM(channel 3, DIMM 0) 31 C
    let request = TempRequest::new([0], [dimm(0, 3, 0)]).unwrap();
    let reading = decode_temperature(&request, &[0x57, 0x01, 0x00, 0x32, 0x1f]).unwrap();

    assert_eq!(reading.cpu(0), Some(CpuReading::MarginBelowTcc(50)));
    assert_eq!(reading.dimm(dimm(0, 3, 0)), Some(DimmReading::Celsius(31)));
}

#[test]
fn four_b_all_cpus_and_all_dimms_capture_decodes() {
    // cpu0..3, all 16 bits on every socket; the only populated module is at
    // channel 3 / DIMM 0.
    let cpus = [0, 1, 2, 3];
    let mut dimms = Vec::new();
    for cpu in cpus {
        for channel in 0..4 {
            for index in 0..4 {
                dimms.push(dimm(cpu, channel, index));
            }
        }
    }
    let request = TempRequest::new(cpus, dimms).unwrap();

    let mut reply = vec![0x57, 0x01, 0x00];
    reply.extend_from_slice(&[0x2f, 0xff, 0xff, 0xff]);
    let mut payload = vec![0xffu8; 64];
    payload[12] = 0x1e;
    reply.extend_from_slice(&payload);

    let reading = decode_temperature(&request, &reply).unwrap();
    assert_eq!(reading.cpus.len(), 4);
    assert_eq!(reading.dimms.len(), 64);
    assert_eq!(reading.cpu(0), Some(CpuReading::MarginBelowTcc(47)));
    assert_eq!(reading.cpu(1), Some(CpuReading::Absent));
    assert_eq!(reading.cpu(2), Some(CpuReading::Absent));
    assert_eq!(reading.cpu(3), Some(CpuReading::Absent));
    assert_eq!(reading.dimm(dimm(0, 3, 0)), Some(DimmReading::Celsius(30)));
    assert_eq!(reading.dimm(dimm(0, 0, 0)), Some(DimmReading::Absent));
    assert_eq!(reading.dimm(dimm(3, 2, 1)), Some(DimmReading::Absent));
}

#[test]
fn four_b_unreadable_dimm_is_distinct_from_absent() {
    let request = TempRequest::new([0], [dimm(0, 0, 0), dimm(0, 0, 1)]).unwrap();
    let reading = decode_temperature(&request, &[0x57, 0x01, 0x00, 0x32, 0xff, 0xfd]).unwrap();
    assert_eq!(reading.dimm(dimm(0, 0, 0)), Some(DimmReading::Absent));
    assert_eq!(reading.dimm(dimm(0, 0, 1)), Some(DimmReading::Unavailable));
}

#[test]
fn four_b_rejects_a_reply_that_does_not_match_the_request() {
    let request = TempRequest::new([0], [dimm(0, 3, 0)]).unwrap();
    // One byte instead of two: the framing is not what was asked for.
    let err = decode_temperature(&request, &[0x57, 0x01, 0x00, 0x32]).unwrap_err();
    assert_eq!(
        err,
        oem_daemon::nm::ProtocolError::LengthMismatch {
            expected: 2,
            actual: 1
        }
    );

    // Missing IANA echo.
    assert_eq!(
        decode_temperature(&request, &[0x32, 0x1f]).unwrap_err(),
        oem_daemon::nm::ProtocolError::EchoMissing
    );
}

#[test]
fn four_six_h_request_and_reply_match_the_capture() {
    // request  sendRequest(1, 0x2e, 0, 0x46, 57 01 00 00 00 a2 01 04)
    assert_eq!(
        encode_msr_read(0).unwrap(),
        vec![0x57, 0x01, 0x00, 0x00, 0x00, 0xa2, 0x01, 0x04]
    );

    // response cc=0, 57 01 00 | 00 0a 5d 80 00 00 00 00
    let limits = decode_msr_1a2(&[
        0x57, 0x01, 0x00, 0x00, 0x0a, 0x5d, 0x80, 0x00, 0x00, 0x00, 0x00,
    ])
    .unwrap();
    assert_eq!(limits.tjmax_c, 93);
    assert_eq!(limits.tcc_offset_c, 10);
    assert_eq!(limits.throttle_target_c(), 83);
    // The margin byte under 16 stress threads was 5.
    assert_eq!(limits.temperature_c(5), 88.0);
    // ... and 37 after the load stopped.
    assert_eq!(limits.temperature_c(37), 56.0);
}

#[test]
fn four_six_h_rejects_an_unusable_msr() {
    // Tjmax 0.
    assert!(decode_msr_1a2(&[0x57, 0x01, 0x00, 0x00, 0x0a, 0x00, 0x80]).is_err());
    // TCC offset (0x5d) is not below Tjmax (0x5d).
    assert!(decode_msr_1a2(&[0x57, 0x01, 0x00, 0x00, 0x5d, 0x5d, 0x80]).is_err());
    // Short reply.
    assert!(decode_msr_1a2(&[0x57, 0x01, 0x00, 0x00]).is_err());
}
