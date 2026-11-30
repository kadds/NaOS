DefinitionBlock ("", "SSDT", 2, "NAOS  ", "QEMUVBLK", 1)
{
    External (\_SB.PCI0.S18_, DeviceObj)
    External (\_SB.PCI0.S20_, DeviceObj)

    Scope (\_SB.PCI0.S18_)
    {
        // The opt-in QEMU launch pins modern virtio-blk at 00:03.0. QEMU
        // assigns the common/notify/device configuration BAR4 at FE000000 and
        // the MSI-X table/PBA BAR1 at FEBD5000 for this fixed device topology.
        // Both windows must be attested so the kernel can reserve the MSI-X
        // table privately while the child maps the unrelated transport BAR.
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0x0000000000000000,
                0x00000000FE000000,
                0x00000000FE003FFF,
                0x0000000000000000,
                0x0000000000004000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0x0000000000000000,
                0x00000000FEBD5000,
                0x00000000FEBD5FFF,
                0x0000000000000000,
                0x0000000000001000)
        })
    }

    Scope (\_SB.PCI0.S20_)
    {
        // util/run.py adds the FAT32 system disk after the opt-in data disk,
        // placing the root virtio-blk function at 00:04.0. Keep its BAR windows
        // attested as well so the root filesystem provider can start.
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0x0000000000000000,
                0x00000000FE004000,
                0x00000000FE007FFF,
                0x0000000000000000,
                0x0000000000004000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0x0000000000000000,
                0x00000000FEBD6000,
                0x00000000FEBD6FFF,
                0x0000000000000000,
                0x0000000000001000)
        })
    }
}
