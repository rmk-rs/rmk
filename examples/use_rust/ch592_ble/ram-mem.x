/* Compiler-generated PDU copies are on the same T_IFS deadline as the radio code.
 * Extend qingke-rt's contiguous startup copy into SRAM. */
SECTIONS
{
    .highcode_mem : ALIGN(4)
    {
        *(.text.memcpy .text.memset)
        *(.text.*compiler_builtins*3mem6memcpy)
        *(.text.*compiler_builtins*3mem6memset)
        . = ALIGN(4);
        _highcode_vma_end = .;
    } >RAM AT>FLASH
}
INSERT AFTER .highcode;
