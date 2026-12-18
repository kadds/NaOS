DefinitionBlock ("", "SSDT", 2, "NAOS  ", "QEMUVP0 ", 1)
{
    External (\_SB.PCI0.S10_, DeviceObj)
    External (\_SB.PCI0.S18_, DeviceObj)
    External (\_SB.PCI0.S20_, DeviceObj)
    External (\_SB.PCI0.S28_, DeviceObj)
    External (\_SB.PCI0.S30_, DeviceObj)

    // P0 Q35 VirtIO topology (no default e1000e at 00:02.0):
    //   00:02.0 (S10_): root virtio-blk-pci
    //   00:03.0 (S18_): virtio-net-pci (net-only) or virtio-rng-pci (all-5)
    //   00:04.0 (S20_): virtio-net-pci (all-5)
    //   00:05.0 (S28_): virtio-serial-pci / virtconsole (all-5)
    //   00:06.0 (S30_): virtio-keyboard-pci (all-5)
    Scope (\_SB.PCI0.S10_)
    {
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
                0x00000000FEBF1000,
                0x00000000FEBF1FFF,
                0x0000000000000000,
                0x0000000000001000)
        })
    }

    Scope (\_SB.PCI0.S18_)
    {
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
                0x00000000FEBF2000,
                0x00000000FEBF2FFF,
                0x0000000000000000,
                0x0000000000001000)
        })
    }

    Scope (\_SB.PCI0.S20_)
    {
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0x0000000000000000,
                0x00000000FE008000,
                0x00000000FE00BFFF,
                0x0000000000000000,
                0x0000000000004000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0x0000000000000000,
                0x00000000FEBF3000,
                0x00000000FEBF3FFF,
                0x0000000000000000,
                0x0000000000001000)
        })
    }

    Scope (\_SB.PCI0.S28_)
    {
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0x0000000000000000,
                0x00000000FE00C000,
                0x00000000FE00FFFF,
                0x0000000000000000,
                0x0000000000004000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0x0000000000000000,
                0x00000000FEBF4000,
                0x00000000FEBF4FFF,
                0x0000000000000000,
                0x0000000000001000)
        })
    }

    Scope (\_SB.PCI0.S30_)
    {
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0x0000000000000000,
                0x00000000FE010000,
                0x00000000FE013FFF,
                0x0000000000000000,
                0x0000000000004000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0x0000000000000000,
                0x00000000FEBF5000,
                0x00000000FEBF5FFF,
                0x0000000000000000,
                0x0000000000001000)
        })
    }
}
