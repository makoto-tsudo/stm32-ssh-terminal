/* STM32H753ZI memory map
 *
 * FLASH: the last two 128 KiB sectors (bank 2, sectors 6 and 7, 0x081C_0000
 * and 0x081E_0000) are reserved for the persistent configuration (SSH host
 * key + settings, two copies written in turn), so the program region is
 * 2048K - 256K = 1792K. See src/storage.rs.
 *
 * RAM is placed in AXI SRAM (D1 domain). The Ethernet DMA can reach AXI SRAM
 * and SRAM1-3, but NOT DTCM (0x2000_0000). Do not move RAM to DTCM, or the
 * Ethernet descriptors/buffers (static PacketQueue) will silently fail.
 */
MEMORY
{
    FLASH : ORIGIN = 0x08000000, LENGTH = 1792K
    RAM   : ORIGIN = 0x24000000, LENGTH = 512K  /* AXI SRAM */
}
