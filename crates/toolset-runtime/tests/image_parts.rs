const CAP: usize = 3_670_016;

#[test]
fn image_one_byte_over_the_cap_returns_an_error_not_a_truncated_image() {
    let bytes = vec![0u8; CAP + 1];
    let result = toolset_runtime::parts::image_part_or_oversize_error("image/png", bytes);
    assert!(
        result.is_err(),
        "an over-cap image must return an error rather than any image part"
    );
}
