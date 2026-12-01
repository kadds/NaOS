# MemoryObject seal 与 ELF 共享映射改造计划

目标是让 `ld-naos` 直接读取稳定的 ELF 源映射，并让符合条件的最终 R/RX 映像页继续使用同一个对象的物理页。

## 1. 内核和 ABI

- 为自有 RAM MemoryObject 增加显式启用 seal 的创建选项及独立的 SEAL right。只有覆盖整个对象的 capability 可以 seal。成功后所有 handle 和 view 都看到同一不可逆的 immutable 状态。
- 能写入或写回可 seal 对象的映射在发布 VMA 前计入对象，直到拆除完成且旧翻译失效后才解除。fork 继承的 VMA 独立计数。存在这类映射时 seal 返回 `EBUSY`。对象锁串行化 seal、可写映射准入和内核字节写入。
- 初版将设备、借用页、pager 和 DMA 排除在可 seal 的 RAM 对象之外。原生只读设备与惰性 pager 的只读属性不赋予 immutable 语义。验证共享映射的边界，避免把有界 view 之外的有效字节映入进程。

## 2. SDK 与映像生产者

- `MemoryObject.seal` 通过 NaoIDL 分派，生成的 C++ 和 Rust 客户端共用该方法。Rust SDK 把 `EBUSY` 映射成 `MemoryError::WouldBlock`，并提供写完后 seal 再发布只读 handle 的路径。
- Linux SDK 以 memfd 的写入和尺寸 seals 强制相同的内容不变语义。资源描述符继续由服务端校验。
- 迁移物化文件和内存中的可执行镜像生产者。Loader-first spawn 验证对象已 immutable，再向子进程传递受限 view。view 起点必须页对齐，末尾可以是页边界或对象末尾。既有 pager 装载路径继续使用其原有启动方式。

## 3. 解析与最终映像

- `ld-naos` 在 `prepare_image` 期间持有只读 SHARED 映射，直接从映射切片解析 ELF。映像的 VMAs 持有独立 backing 引用。
- ELF 映像计划在相同权限的页面内按 backing 划分 run。整页、对齐、完整文件支持且最终字节仍与源相同的 R/RX 页面可映射 sealed 源对象。RW、BSS、部分文件页和最终字节改变的页面使用独立 backing。
- 在同一 VM reservation 中安装两种 run。安装失败时统一释放整个 reservation。此阶段复用现有 relocation workspace。

## 4. 验收

- Linux workspace preflight 覆盖 seal 后别名写入失败、源页与私有页的 run 划分及映像安装失败的回滚。
- NaOS 构建和 opt-in QEMU 验证覆盖 seal 与已有可写映射、loader-first 接收 sealed 映像、以及最终 R/RX 页与源对象共享。用 build-local serial log 判定启动结果。

## 验证记录

- Linux `cargo test --locked --workspace` 和 NaOS Debug 全量构建通过。
- QEMU ISO 启动中，`mobj-share` 通过生成的 IDL 客户端验证缺少 SEAL right 或传入部分 view 时返回 `EACCES`，可写映射存活时返回 `EBUSY`，seal 后旧别名不能再建可写映射。
- Loader-first 探针先验证未 seal 的映像被拒绝，再从 sealed 映像执行目标。目标入口位于完整的文件支持 RX 页，目标校验了 RW 页的相对重定位和 ProcessStart 参数，返回 42。init hook 返回 0，系统进入用户 shell。
