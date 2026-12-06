# ADR：使用最小 Multiboot 模块集启动磁盘系统根

- 状态：Accepted
- 日期：2026-11-30
- 负责人：NaOS kernel / userland 维护者
- 适用范围：NaOS x86-64、GRUB、Multiboot2、QEMU Q35、MBR/FAT32 系统分区
- 相关文档：[总体架构](ARCHITECTURE.md)、[用户态文件系统 ADR](USERSPACE_FILESYSTEM_ADR.md)、[Capability 与 Invocation ADR](OBJECT_CALL_ADR.md)、[用户态动态链接器 ADR](USERSPACE_DYNAMIC_LINKER_ADR.md)

## 1. 背景

旧启动路径把完整系统根作为内存块镜像交付，导致系统文件同时存在于构建树和启动镜像中。该路径也要求内核启动和用户态文件系统继续维护对 root image、ramdisk 与磁盘 init 的特殊处理。

根盘服务本身依赖 platformd 提供的 PCI 拓扑、pcied 的设备发现和逐功能授权、VirtIO block driver，以及文件系统 worker。GRUB 能从启动分区读取这些早期组件，用户态系统服务和普通程序则可以等根卷挂载后从磁盘加载。

## 2. 决策

### 2.1 早期模块和磁盘文件布局

GRUB 从选中的系统分区加载挂载真实根所需的 ELF，并通过已有 Multiboot2 module token 交接。挂根需要五个早期服务模块：`vfsd`、`platformd`、`pcied`、`pdrv-vblk` 和 `rootfsd`。`rootfsd` token 指向 `/bin/sys/exfatd`，不要求再复制一份同内容文件。启动集合另含 `ld-naos`，内核在启动早期服务前校验它的 ET_DYN 布局。

系统 ELF 放在 `/bin/sys/`，硬件驱动放在 `/bin/drive/`，普通命令放在 `/bin/`。init、ttyd、consoled、BusyBox 和 shell 不属于早期模块，根挂载后从磁盘加载。GRUB token 继续表示既有启动角色，文件路径只供 GRUB 读取。

启动使用现有 module、只读 MemoryObject 和资源 URI 交接机制。内核校验并保留早期模块，继续通过受限 ServiceDirectory 启动平台和 PCI 服务。启动架构不引入 cpio、tar 启动包、通用文件清单、boot-file 参数或模块导入 RamFs。

### 2.2 根盘选择和挂载

根设备必须来自 pcied 发布的权威 block catalog。系统启动只使用唯一符合条件的设备，不按发现顺序选盘。当前系统分区规则是 MBR 上唯一匹配的 FAT32 主分区。探测 LBA 0 使用只读 lease，挂载 worker 获得选定分区范围的 lease。

正常启动只挂载既有介质。启动流程不会格式化、清零、修复介质或在失败时切换到内存系统。ISO 与 BIOS 磁盘启动都使用同一组早期模块，并连接实际系统根盘。

### 2.3 system root 交接

依赖顺序为 platformd、pcied、获准的根盘驱动、block catalog、文件系统 worker、挂载事务、磁盘 initd。vfsd 只有在 system root 完成挂载提交与绑定后才发布根路由，并从 `/bin/sys/initd` 启动 initd，传入对应的 root/cwd。

启动文件路径不授予设备访问权。pcied 保留 per-function grant 和进程生命周期监管，vfsd 不绕过 pcied 授予硬件资源。普通用户进程与服务继续使用既有 capability 权限。

根挂载前的 worker 失败会阻止 initd 启动。交接后的 worker 退出或块设备 lease 关闭会使 vfsd 报告 system root 失效并停止服务。该路径不执行隐式回退或自动重启。

### 2.4 启动工具和运行时文件

CMake 生成系统树，启动器把它 staging 到 build-local FAT32 分区，并从同一构建生成 ISO。重复使用旧 build 目录时，启动器先移除过时启动路径，再刷新系统树，避免旧 ELF 填满持久化分区。

离线工具负责创建或准备磁盘。普通服务启动不会格式化媒体。`run.py` 管理 build-local 镜像、QEMU 进程和退出状态。启动烟测的串口判定由测试 wrapper 完成。Debug smoke 构建可启用 `NAOS_TEST_KERNEL_LOG_MIRROR`，把服务 stdout 日志额外镜像到 kernel log，供串口验收读取；普通 Release 服务日志只走 stdout。

常规用户态服务通过 bootstrap stdout Stream 输出日志，使日志遵循进程的 stdio 绑定和重定向。C/C++ 服务使用 stdio，Rust 服务的 `log` facade 写入同一个 stdout Stream。需要让烟测结果同时出现在 native kernel log 和 stdout 时，烟测代码显式写入两个通道。Debug CMake smoke 构建默认启用 `NAOS_TEST_KERNEL_LOG_MIRROR`，使串口 wrapper 能检查普通服务启动日志；Release 默认关闭该镜像。运行时在 bootstrap 完成前以及分配器无法正常工作的紧急错误保留低层 `_s_log` 路径。

## 3. 后果

GRUB 只需提前驻留挂根依赖闭包。系统 init 和常规程序从唯一的磁盘系统树加载，不再需要完整 root image、ramdisk boot path 或 init module。kernel 与文件系统 worker 继续通过现有 capability 和协议边界协作。

早期模块物理页仍在启动期间保留。此前测得五个挂根服务的 ELF 总计 3,826,704 字节，按页预留 3,842,048 字节。pcied 为可服务多个设备的驱动启动路径复制 ELF 时，模块原始页仍保留。MemoryObject 内容通过映射直接访问。

当前根介质范围限定为 QEMU Q35 下的 MBR/FAT32 系统盘。设备 BAR 使用对应 Q35 固件资源配置。根路由生命周期故障会停止系统服务，系统不尝试从另一份隐藏根继续运行。

## 4. 验证记录

Debug 验证使用 Q35、512 MiB 内存和两颗 vCPU。BIOS 磁盘、BIOS ISO 和 UEFI ISO 启动到真实根。BIOS 磁盘和 BIOS ISO 的两次启动持久化测试验证 block 写入、flush、读回及重启后的 FAT32 marker。

只读根盘、缺失磁盘 init、多个候选盘、没有根盘、损坏 FAT32 引导扇区、交接后的文件系统 worker 退出和块驱动退出均有 guest 侧失败测试。负向介质测试确认失败过程中镜像内容未改变。

Q35 PCI 回归覆盖 PCI 枚举、无 IOMMU 时的 bus mastering 禁用、VT-d 中断重映射、EDU 单设备和双设备授权、Rocker MSI-X、ACPI Global Lock 与 SCI/GPE 热插拔。VirtIO block 测试覆盖 MSI-X、数据读写和 opt-in DMA 故障后的资源清理。AMD-Vi 不属于本 ADR 的决策或验收范围。

Linux Rust workspace 测试、完整 Debug 构建及 14 项定向 CTest 通过。buddy 物理页分配器启动高水位测量为 9,731 至 17,487 页，约 38.0 至 68.3 MiB，guest 配置为 512 MiB。该数值统计 buddy 管理页，不包含固件与 MMIO 区域。

## 5. initd 启动交接决策

启动配置以受限 `configset` 交付。内核启动 `vfsd`，由其准备 early roles、提交挂根事务，并在真实根挂载后准备绑定到密封映像的 system launch profiles。`vfsd` 通过受限 `ManagedServiceLauncher` 向 initd 返回 deferred Process；`initd` 自己调用 `Process.start` 并负责就绪、依赖和进程生命周期监督。内核的 `BootLaunchControl` 保留映像、调用者实例、profile 授权和启动依赖的最终校验。具体职责边界、替代方案及后果见[initd 服务治理 ADR](USERSPACE_INITD_ADR.md)。
