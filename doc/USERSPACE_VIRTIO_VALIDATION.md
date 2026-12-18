# 用户态 VirtIO P0 验证记录

2026-12-17 · x86-64 · 对照 [P0 决策](USERSPACE_VIRTIO_ADR.md)

## P0.1 共享队列和 PCI

基线为 MIT 许可的 `virtio-drivers 0.13.0`，上游提交
`c5d3ea74d5896036c4760d6199c1a1cc1257b659`。发布包 SHA-256 为
`cfdc1c628cdd8ce7c3b9e65a8ed550d0338e9ef9f911e729666f1cce097de2f7`。
补丁位于 `naos/third_party/virtio-drivers/src/queue.rs`、`queue/mapped.rs`、`device/blk.rs`、
`device/rng.rs`、`device/net/mod.rs`、`device/console.rs` 和 `device/input.rs`。
工作区锁文件固定依赖版本。NaOS 构建使用 alloc，关闭默认 feature。

| 命令 | 预期和实测 |
| --- | --- |
| `cargo test --locked --workspace` | Linux 工作区和文档测试通过。PCI 测试覆盖 blk/rng/net/console/input 身份与配置区最小长度边界；`virtio_pool` 覆盖取消后迟到完成与发布失败不耗池；`virtio_input` 覆盖按下、重复、释放与修饰键/扩展键翻译。 |
| `cargo test --locked -p virtio-drivers --lib --no-default-features --features alloc` | 基线 54 项，补丁后 58 项通过（含队列校验与 net 头部/完成校验）。 |
| `python3 tests/run_qemu_args_test.py` | 临时配置用于指定启动，随后恢复默认配置，测试通过。 |

模拟队列深度为 64，16 条三段读链按逆序完成，剩余描述符数从 16 恢复到 64，两个 16 位索引跨越零点。
测试检查描述符内的模拟 IOVA，拒绝高位 ID、非链头、未知或重复链头、完成数过多、长度超限和错误段序。
错误时保留链。队列占满后，回收一条即可恢复提交。
共享会话层（`virtio_session.rs` + `virtio_pool.rs`）被 `virtioblkd` 以及全部四类可选驱动（`virtioiod`）复用。

## P0.2 根盘

使用仓库固定的 Rust fork 和已有 stage1 工具链。两个目录均为 Debug，启用
`NAOS_PCIED_MSI_ROUTE_SMOKE`，仅故障构建启用 `NAOS_PCIED_VIRTIO_BLOCK_FAULT_SMOKE`。
运行完整默认目标，使用测试专用 Q35、Intel IOMMU 中断重映射、根盘、32 MiB 私有盘和
`qemu_virtio_blk_ssdt.aml`。

```sh
cmake --build build-debug -j12
cmake --build build-virtio-fault -j12
ctest --test-dir build-debug -R '^q35_virtio_block_msix_io_boot$' --output-on-failure
ctest --test-dir build-virtio-fault -R '^q35_virtio_block_terminal_dma_fault_boot$' --output-on-failure
```

常规构建通过，CTest 用时 22.99 秒。两次启动之间，宿主直接读取磁盘比对随机标记，
第二次启动后检查标记确已删除。故障构建通过，验证私盘未映射 IOVA 触发 IOMMU DMAR fault、
返回客户端 `EIO`、释放 MSI-X 与 DMA 域并撤销 catalog。

### 仅根盘启动（无可选 VirtIO 硬件）

```sh
python3 tests/boot_smoke.py --build-dir build-debug --timeout 25 --no-gdb --measure-startup --startup-samples 1 --check-boot q --machine q35 -m 512 -n
python3 tests/boot_smoke.py --build-dir build-debug --timeout 25 --no-gdb --measure-startup --startup-samples 1 --check-boot --uefi q --machine q35 --iso -m 512 -n
```

BIOS 磁盘启动和 UEFI ISO 启动均在缺少 rng/net/console/input 硬件时正常到达 shell，
单次测得从 QEMU 启动到 shell 分别为 3.45 秒和 4.09 秒。

## P0.3 RNG 与 Net

新增协议与服务：
- `VirtioDeviceAccess` (`idl/system/virtio_device_access.naidl`)：由 `pcied` 按设备类发布受限代理（`naos://system/pci/{rng,net,console,input}`），客户端不取得 PCI/DMA/IRQ 或私有目录权限。
- `EntropySource` (`idl/system/entropy_source.naidl`)：单队列（深度 8）、仅可写描述符、每 10 ms 限流与短完成校验。
- `NetworkDevice` (`idl/system/network_device.naidl`)：RX 队列 0（深度 16）与 TX 队列 1（深度 16）共享单路 MSI-X，关闭 MQ、合并接收与 offload，读取 MAC 与链路状态，支持异步收发与有界背压。

```sh
ctest --test-dir build-debug -R '^q35_virtio_(rng|net)_boot$' --output-on-failure
```

- `q35_virtio_rng_boot`（11.61 s）：Q35 + Intel IOMMU IR + `virtio-rng-pci` (`max-bytes=16,period=100`)。验证拒绝 `size=0`、三次短完成均满足 `1 <= count <= 16`、来源标识一致且未触碰尾字节。
- `q35_virtio_net_boot`（11.47 s）：Q35 + Intel IOMMU IR + `qemu_virtio_p0_ssdt.aml` + `virtio-net-pci` (`mac=52:54:00:12:34:56`) + `-netdev stream` Unix 宿主对端。验证 `get_info`、非法帧长拒绝、空闲非阻塞 `receive` 返回 `EAGAIN`，以及超过队列深度的 24 帧双向突发收发与拥塞恢复。

## P0.4 Console 与 Input

复用现有系统协议：
- `Stream` (`idl/system/stream.naidl`)：port 0 的 RX 0 / TX 1（各深度 8），8 KiB 接收缓冲上限，满时暂停补链形成背压，消费后自动补链恢复；保留现有启动串口。
- `InputEventSource` (`idl/system/input_event_source.naidl`)：eventq 0（深度 32）+ statusq 1（深度 8），查询 `IdName` 与 `EV_KEY` 位图，`DRIVER_OK` 前预填全部事件缓冲并在空闲期持续监听缓存早期事件；修正 `channel_create` 元权限补充 `NA_RIGHT_INSPECT` 以支持用户态原始通道经 NaoIDL 移交。

```sh
ctest --test-dir build-debug -R '^q35_virtio_(console|input)_boot$' --output-on-failure
```

- `q35_virtio_console_boot`（11.71 s）：Q35 + `virtio-serial-pci` + `virtconsole` Unix 宿主对端。验证空闲非阻塞读返回错误、双向字符回环（`NAOS-CON-HELLO` / `HOST-CON-ACK`），以及宿主发送 16 KiB（大于 8 KiB 驱动缓存）时慢读者暂停 250 ms 后完整无损恢复。
- `q35_virtio_input_boot`（11.88 s）：Q35 + `virtio-keyboard-pci` + QEMU monitor `sendkey`。订阅后注入 `shift-a` 和 `ctrl-right`，客户端精确收到 8 条 `KeyEvent`（含左 Shift、`'a'` 按下/释放、左 Ctrl、右方向扩展键按下/释放及修饰位），重复键路径由 `virtio_input::tests` 单元测试覆盖。

## P0.5 五类设备同机并发与故障隔离

在同一 Q35 + Intel IOMMU IR + `qemu_virtio_p0_ssdt.aml` 拓扑下同时挂载：
- `00:02.0`：根盘 `virtio-blk-pci`
- `00:03.0`：`virtio-rng-pci`
- `00:04.0`：`virtio-net-pci`
- `00:05.0`：`virtio-serial-pci` + `virtconsole`
- `00:06.0`：`virtio-keyboard-pci`

```sh
ctest --test-dir build-debug -R '^q35_virtio_(rng|net|console|input|p0_all)_boot$' --output-on-failure
```

5 项 CTest 全部通过（总计 79.33 s，`q35_virtio_p0_all_boot` 用时 32.65 s）。关键串口记录（`build-debug/kernel_out.log`）：

```text
Virtio block online capacity_sectors=524288 read_only=false flush=true queue_size=256 max_transfer_blocks=128 read_batch_max_requests=16 dma=isolated interrupt=msix
Virtio RNG online source_id=1125 queue_size=8
Virtio net online mac=52:54:00:12:34:56 mtu=1500 link_up=1 rx_depth=16 tx_depth=16
Virtio console online rx_depth=8 tx_depth=8
Virtio input online name='QEMU Virtio Keyboard ' event_depth=32
published optional PCI broker class=rng uri=naos://system/pci/rng count=1
published optional PCI broker class=net uri=naos://system/pci/net count=1
published optional PCI broker class=console uri=naos://system/pci/console count=1
published optional PCI broker class=input uri=naos://system/pci/input count=1
Virtio P0 concurrent 5-device IO verified
PCI DMA domain teardown complete segment=0 bus=0 device=6 function=0 mappings=36
removed optional PCI driver class=input address=0000:00:06.0
PCI DMA domain teardown complete segment=0 bus=0 device=5 function=0 mappings=20
removed optional PCI driver class=console address=0000:00:05.0
PCI DMA domain teardown complete segment=0 bus=0 device=4 function=0 mappings=36
removed optional PCI driver class=net address=0000:00:04.0
PCI DMA domain teardown complete segment=0 bus=0 device=3 function=0 mappings=10
removed optional PCI driver class=rng address=0000:00:03.0
Virtio P0 verified per-class fault isolation for input, console, net, and rng
Virtio P0 all 5 devices verified concurrently
```

P0.1 至 P0.5 全部通过验收。

## 默认 Q35 五设备启动、`VirtioConsole` 多端口与 `kernel_log` 转发

在 P0 验收基础上进一步完成：
- 默认 Q35 启动（`util/run.py` + `run/cfg/qemu_virtio_root.asl` 的 `NAOS_P0_FULL` 拓扑，同时兼容 SeaBIOS 与 OVMF UEFI）默认挂载五类 VirtIO 设备：`blk` (`02.0`)、`rng` (`03.0`)、`net` (`04.0`)、`console` (`05.0`, `max_ports=4`, port 0 `console0` + port 1 `kernel_log` -> `<build-dir>/virtio_klog.log`)、`input` (`06.0`)。
- 新增 `VirtioConsole` 系统协议（`idl/system/virtio_console.naidl`）：支持 `get_info`、`list_ports`、动态 `open_port`（返回独立双向 `Stream` 端点）、`close_port` 与 `send_control`。
- `virtio_console` 启动后从 VFS 读取 `/etc/virtio-console.toml`（默认镜像由 `run/cfg/virtio-console.toml` 打包），按配置初始化多端口队列；对 `role = "kernel_log"` 端口自动拉取内核发布的 `naos://kernel/log/stream` 并转发至宿主 `virtio_klog.log`（保留原 COM1 `kernel_out.log` 不变）。

验证结果：
- `cargo test --locked --workspace` 与 `python3 tests/run_qemu_args_test.py` 通过。
- `ctest --test-dir build-debug -R '^q35_virtio_(rng|net|console|input|p0_all|block_msix_io)_boot$' --output-on-failure`：6/6 通过（含 `VirtioConsole` 动态开关/控制消息/背压恢复及 `virtio_klog.log` 内容校验）。
- 默认 Q35 BIOS 启动与默认 Q35 UEFI (`--uefi --iso`) 启动均正常到达 shell，5 类 VirtIO 驱动全部上线，`/etc/virtio-console.toml` 正常加载，`build-debug/virtio_klog.log` 写入 14,612 字节内核日志。
