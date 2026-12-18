/* STM32H753ZI memory map
 *
 * FLASH: the last 128 KiB sector (bank 2, sector 7, 0x081E_0000) is reserved
 * for persistent configuration (SSH host key, later users/settings), so the
 * program region is 2048K - 128K = 1920K. See src/hostkey.rs.
 *
 * RAM is placed in AXI SRAM (D1 domain). The Ethernet DMA can reach AXI SRAM
 * and SRAM1-3, but NOT DTCM (0x2000_0000). Do not move RAM to DTCM, or the
 * Ethernet descriptors/buffers (static PacketQueue) will silently fail.
 */
MEMORY
{
    FLASH : ORIGIN = 0x08000000, LENGTH = 1920K
    RAM   : ORIGIN = 0x24000000, LENGTH = 512K  /* AXI SRAM */
}
