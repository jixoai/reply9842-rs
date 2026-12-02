use r9842_codec::{Level, pick_body_level, pick_delta_level};

const MIB: usize = 1024 * 1024;

#[test]
fn numeric_levels() {
    assert_eq!(Level::Fast.zstd(), 1);
    assert_eq!(Level::Default.zstd(), 3);
    assert_eq!(Level::Delta.zstd(), 6);
    assert_eq!(Level::Better.zstd(), 9);
    assert_eq!(Level::Balanced.zstd(), 12);
    assert_eq!(Level::Best.zstd(), 19);
    assert_eq!(i32::from(Level::Best), 19);
    assert_eq!(i32::from(Level::Balanced), 12);
}

#[test]
fn body_level_thresholds() {
    assert_eq!(pick_body_level(0), Level::Best);
    assert_eq!(pick_body_level(2 * MIB - 1), Level::Best);
    assert_eq!(pick_body_level(2 * MIB), Level::Best);
    assert_eq!(pick_body_level(2 * MIB + 1), Level::Balanced);
    assert_eq!(pick_body_level(8 * MIB - 1), Level::Balanced);
    assert_eq!(pick_body_level(8 * MIB), Level::Balanced);
    assert_eq!(pick_body_level(8 * MIB + 1), Level::Better);
    assert_eq!(pick_body_level(64 * MIB), Level::Better);
}

#[test]
fn delta_level_thresholds() {
    assert_eq!(pick_delta_level(0), Level::Better);
    assert_eq!(pick_delta_level(8 * MIB - 1), Level::Better);
    assert_eq!(pick_delta_level(8 * MIB), Level::Better);
    assert_eq!(pick_delta_level(8 * MIB + 1), Level::Delta);
    assert_eq!(pick_delta_level(8 * MIB + 1).zstd(), 6);
}
