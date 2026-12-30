DefinitionBlock ("", "SSDT", 2, "NAOS  ", "QEMUVBLK", 1)
{
#ifdef NAOS_P0_FULL
    External (\_SB.PCI0.S10_, DeviceObj)
    External (\_SB.PCI0.S18_, DeviceObj)
    External (\_SB.PCI0.S20_, DeviceObj)
    External (\_SB.PCI0.S28_, DeviceObj)
    External (\_SB.PCI0.S30_, DeviceObj)
#ifdef NAOS_VIRTIO_GPU
    External (\_SB.PCI0.S38_, DeviceObj)
#endif

#ifdef NAOS_OVMF
    // OVMF 32-bit PCI aperture (X-PciMmio64Mb=0) for default 5-device Q35 boot:
    //   00:02.0 (blk), 00:03.0 (rng), 00:04.0 (net), 00:05.0 (console), 00:06.0 (input)
#define P0_BAR4_0_MIN 0x81010000
#define P0_BAR4_0_MAX 0x81013FFF
#define P0_BAR1_0_MIN 0x81025000
#define P0_BAR1_0_MAX 0x81025FFF
#define P0_BAR4_1_MIN 0x81014000
#define P0_BAR4_1_MAX 0x81017FFF
#define P0_BAR1_1_MIN 0x81026000
#define P0_BAR1_1_MAX 0x81026FFF
#define P0_BAR4_2_MIN 0x81018000
#define P0_BAR4_2_MAX 0x8101BFFF
#define P0_BAR1_2_MIN 0x81027000
#define P0_BAR1_2_MAX 0x81027FFF
#define P0_BAR4_3_MIN 0x8101C000
#define P0_BAR4_3_MAX 0x8101FFFF
#define P0_BAR1_3_MIN 0x81028000
#define P0_BAR1_3_MAX 0x81028FFF
#define P0_BAR4_4_MIN 0x81020000
#define P0_BAR4_4_MAX 0x81023FFF
#define P0_BAR1_4_MIN 0x81029000
#define P0_BAR1_4_MAX 0x81029FFF
#define P0_BAR4_5_MIN 0x81024000
#define P0_BAR4_5_MAX 0x81027FFF
#define P0_BAR1_5_MIN 0x8102A000
#define P0_BAR1_5_MAX 0x8102AFFF
#else
    // SeaBIOS BAR layout for default 5-device Q35 boot:
    //   00:02.0 (blk), 00:03.0 (rng), 00:04.0 (net), 00:05.0 (console), 00:06.0 (input)
#define P0_BAR4_0_MIN 0xFE000000
#define P0_BAR4_0_MAX 0xFE003FFF
#define P0_BAR1_0_MIN 0xFEBF1000
#define P0_BAR1_0_MAX 0xFEBF1FFF
#define P0_BAR4_1_MIN 0xFE004000
#define P0_BAR4_1_MAX 0xFE007FFF
#define P0_BAR1_1_MIN 0xFEBF2000
#define P0_BAR1_1_MAX 0xFEBF2FFF
#define P0_BAR4_2_MIN 0xFE008000
#define P0_BAR4_2_MAX 0xFE00BFFF
#define P0_BAR1_2_MIN 0xFEBF3000
#define P0_BAR1_2_MAX 0xFEBF3FFF
#define P0_BAR4_3_MIN 0xFE00C000
#define P0_BAR4_3_MAX 0xFE00FFFF
#define P0_BAR1_3_MIN 0xFEBF4000
#define P0_BAR1_3_MAX 0xFEBF4FFF
#define P0_BAR4_4_MIN 0xFE010000
#define P0_BAR4_4_MAX 0xFE013FFF
#define P0_BAR1_4_MIN 0xFEBF5000
#define P0_BAR1_4_MAX 0xFEBF5FFF
#define P0_BAR4_5_MIN 0xFE014000
#define P0_BAR4_5_MAX 0xFE017FFF
#define P0_BAR1_5_MIN 0xFEBF6000
#define P0_BAR1_5_MAX 0xFEBF6FFF
#endif

    Scope (\_SB.PCI0.S10_)
    {
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR4_0_MIN, P0_BAR4_0_MAX, 0, 0x4000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR1_0_MIN, P0_BAR1_0_MAX, 0, 0x1000)
        })
    }

    Scope (\_SB.PCI0.S18_)
    {
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR4_1_MIN, P0_BAR4_1_MAX, 0, 0x4000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR1_1_MIN, P0_BAR1_1_MAX, 0, 0x1000)
        })
    }

    Scope (\_SB.PCI0.S20_)
    {
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR4_2_MIN, P0_BAR4_2_MAX, 0, 0x4000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR1_2_MIN, P0_BAR1_2_MAX, 0, 0x1000)
        })
    }

    Scope (\_SB.PCI0.S28_)
    {
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR4_3_MIN, P0_BAR4_3_MAX, 0, 0x4000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR1_3_MIN, P0_BAR1_3_MAX, 0, 0x1000)
        })
    }

    Scope (\_SB.PCI0.S30_)
    {
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR4_4_MIN, P0_BAR4_4_MAX, 0, 0x4000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR1_4_MIN, P0_BAR1_4_MAX, 0, 0x1000)
        })
    }
#ifdef NAOS_VIRTIO_GPU
    Scope (\_SB.PCI0.S38_)
    {
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR4_5_MIN, P0_BAR4_5_MAX, 0, 0x4000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, P0_BAR1_5_MIN, P0_BAR1_5_MAX, 0, 0x1000)
        })
    }
#endif
#else
#ifdef NAOS_EDU_MULTI
#define ROOT_DEVICE \_SB.PCI0.S28_
#else
#ifdef NAOS_EXTRA_PCI
#define ROOT_DEVICE \_SB.PCI0.S20_
#else
#define ROOT_DEVICE \_SB.PCI0.S18_
#endif
#endif
    External (ROOT_DEVICE, DeviceObj)

#ifdef NAOS_OVMF
#define VIRTIO_BAR_MIN 0x81084000
#define VIRTIO_BAR_MAX 0x81087FFF
#define MSIX_BAR_MIN   0x81089000
#define MSIX_BAR_MAX   0x81089FFF
#else
#ifdef NAOS_NO_VGA
#define VIRTIO_BAR_MIN 0xFEBFC000
#define VIRTIO_BAR_MAX 0xFEBFFFFF
#define MSIX_BAR_MIN   0xFEBC4000
#define MSIX_BAR_MAX   0xFEBC4FFF
#else
#define VIRTIO_BAR_MIN 0xFE000000
#define VIRTIO_BAR_MAX 0xFE003FFF
#ifdef NAOS_EDU
#define MSIX_BAR_MIN   0xFEB95000
#define MSIX_BAR_MAX   0xFEB95FFF
#else
#ifdef NAOS_ROCKER
#define MSIX_BAR_MIN   0xFEBD9000
#define MSIX_BAR_MAX   0xFEBD9FFF
#else
#define MSIX_BAR_MIN   0xFEBD5000
#define MSIX_BAR_MAX   0xFEBD5FFF
#endif
#endif
#endif
#endif

    Scope (ROOT_DEVICE)
    {
        // SeaBIOS allocates the test devices first. These windows describe
        // the resulting VirtIO transport BAR4 and private MSI-X BAR1.
        Name (_CRS, ResourceTemplate ()
        {
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, VIRTIO_BAR_MIN, VIRTIO_BAR_MAX, 0, 0x4000)
            QWordMemory (ResourceConsumer, PosDecode, MinFixed, MaxFixed,
                NonCacheable, ReadWrite,
                0, MSIX_BAR_MIN, MSIX_BAR_MAX, 0, 0x1000)
        })
    }
#endif
}
