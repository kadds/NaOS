DefinitionBlock ("", "SSDT", 2, "NAOS  ", "QEMUVBLK", 1)
{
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
#define VIRTIO_BAR_MIN 0x81080000
#define VIRTIO_BAR_MAX 0x81083FFF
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
}
