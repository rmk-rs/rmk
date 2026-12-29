#[cfg(not(target_os = "none"))]
pub fn read_embedded_firmware_hash() -> u32 {
    0
}

/// Return the CRC-32 of the currently running firmware binary.
///
/// End at the load image of .data. The linker aligns the empty veneer
/// section beyond it, but objcopy omits that trailing gap from the BIN.
#[cfg(target_os = "none")]
pub fn read_embedded_firmware_hash() -> u32 {
    unsafe extern "C" {
        static __vector_table: u8;
        static __sidata: u8;
        static __sdata: u8;
        static __edata: u8;
    }
    let start = core::ptr::addr_of!(__vector_table);
    let data_len = core::ptr::addr_of!(__edata) as usize - core::ptr::addr_of!(__sdata) as usize;
    let len = core::ptr::addr_of!(__sidata) as usize + data_len - start as usize;
    // SAFETY: cortex-m-rt defines these symbols around the running image in flash.
    let data = unsafe { core::slice::from_raw_parts(start, len) };
    crate::crc32::crc32(data)
}
