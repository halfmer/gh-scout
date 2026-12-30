# FPGA 板卡资料与 AI 画板参考

优先看 **Pi 5 Artix** 的 PCIe 链路和 **Zynq-7035** 的电源、DDR3L、核心板与底板分工。两者的作者都报告过实板测试。要研究 M.2 加速卡外形和高密度布局，再看 **M.2 FPGA Accelerator**。该板作者明确提示未打样，DDR3 有串扰风险。

## 先选参考工程

下表精选了 9 个仓库的 10 套工程，链接直接指向上游文件。需要打开多页原理图或修改布局时，请下载对应版本的完整工程，保留子页和库的相对路径。仓库只收录资料索引，第三方设计文件保留在各自的上游仓库。

| 参考项目 | 原理图 | PCB | 适合参考的内容与限制 |
| --- | --- | --- | --- |
| [Pi 5 Artix-7 HAT](https://github.com/m1geo/Pi5-Artix-FPGA-Hat) | [KiCad](https://github.com/m1geo/Pi5-Artix-FPGA-Hat/blob/HEAD/PCB/Pi5-Artix50T-Hat.kicad_sch) | [四层板](https://github.com/m1geo/Pi5-Artix-FPGA-Hat/blob/HEAD/PCB/Pi5-Artix50T-Hat.kicad_pcb) | 作者报告 SPI 编程、PCIe 实测可用。优先看器件供电、配置与主机接口。硬件许可见 MIT 文件。 |
| [Zynq-7035 核心板](https://github.com/yangbrea/zynq7035-hardware) | [KiCad 10](https://github.com/yangbrea/zynq7035-hardware/blob/HEAD/som/XC7Z035.kicad_sch) | [八层板](https://github.com/yangbrea/zynq7035-hardware/blob/HEAD/som/XC7Z035.kicad_pcb) | 中文文档。核对双组 DDR3L、电源时序、Bank 电压和板对板连接。作者报告已打样验证。 |
| [Zynq-7035 底板](https://github.com/yangbrea/zynq7035-hardware) | [KiCad 10](https://github.com/yangbrea/zynq7035-hardware/blob/HEAD/carrier/XC7Z035_Carrier.kicad_sch) | [四层板](https://github.com/yangbrea/zynq7035-hardware/blob/HEAD/carrier/XC7Z035_Carrier.kicad_pcb) | PCIe x4 插槽、双 SFP+、FMC。注意区分主机插槽和端点卡金手指。 |
| [M.2 FPGA Accelerator](https://github.com/KaiPereira/M.2-FPGA-Accelerator) | [KiCad](https://github.com/KaiPereira/M.2-FPGA-Accelerator/blob/HEAD/PCB/PCB.kicad_sch) | [六层板](https://github.com/KaiPereira/M.2-FPGA-Accelerator/blob/HEAD/PCB/PCB.kicad_pcb) | Artix-7、M.2 2280 M-Key、DDR3。检出 5,506 个走线段，实板表现未知。未确认复用许可。 |
| [Titan](https://github.com/jsloan256/titan) | [Altium](https://github.com/jsloan256/titan/blob/HEAD/003-00004.SchDoc) | [PcbDoc](https://github.com/jsloan256/titan/blob/HEAD/003-00004.PcbDoc) | ECP5 PCIe 开发卡。查看 PCIe x1、DDR3、时钟和 JTAG 子页。 |
| [Artix-7 PCIe DAQ](https://github.com/rotisserieChkn/artix7pcieDaq) | [KiCad](https://github.com/rotisserieChkn/artix7pcieDaq/blob/HEAD/hardware/fpgaPcie.kicad_sch) | [PCB](https://github.com/rotisserieChkn/artix7pcieDaq/blob/HEAD/hardware/fpgaPcie.kicad_pcb) | 采集板，仍在开发。作者说明硬件按 CERN-OHL-W-2.0 许可，软件另有许可。 |
| [TentaLab](https://github.com/regymm/PCIe-DMA-DDR3-Accelerator) | [KiCad](https://github.com/regymm/PCIe-DMA-DDR3-Accelerator/blob/HEAD/1-baseboard/TentaLab/tentalab.kicad_sch) | [PCB](https://github.com/regymm/PCIe-DMA-DDR3-Accelerator/blob/HEAD/1-baseboard/TentaLab/tentalab.kicad_pcb) | 加速平台的 CM5 底板，适合参考多卡连接和插槽供电。 |
| [Apertus Kintex PCIe](https://github.com/TommyE79/Apertus-Axiom-Kintex-PCIe) | [KiCad](https://github.com/TommyE79/Apertus-Axiom-Kintex-PCIe/blob/HEAD/PCIexpress_x4_half.kicad_sch) | [PCB](https://github.com/TommyE79/Apertus-Axiom-Kintex-PCIe/blob/HEAD/PCIexpress_x4_half.kicad_pcb) | 有分 Bank、电源、时钟、DDR3 SO-DIMM 和 SFP+ 子页。仅查到 204 个走线段，勿假设布线完成。 |
| [基础 ECP5](https://github.com/mattvenn/basic-ecp5-pcb) | [旧版 KiCad](https://github.com/mattvenn/basic-ecp5-pcb/blob/HEAD/hardware/basic-ecp5-pcb.sch) | [PCB](https://github.com/mattvenn/basic-ecp5-pcb/blob/HEAD/hardware/basic-ecp5-pcb.kicad_pcb) | 适合先做供电、时钟、配置和 PMOD 最小系统。老工程请在副本中转换格式。 |
| [Cyclone IV 最小系统](https://github.com/musuixin01/fpga-multilayer-board-design) | [Altium](https://github.com/musuixin01/fpga-multilayer-board-design/blob/HEAD/PCB_SYN/SYN.SchDoc) | [四层板](https://github.com/musuixin01/fpga-multilayer-board-design/blob/HEAD/PCB_SYN/SYN.PcbDoc) | 中文说明，适合看电源、配置 Flash、JTAG 与板级检查流程。 |

补充阅读可看 [Artix-7 M.2 参考原理图 PDF](https://github.com/jswenke/xc7a200t-ddr/blob/HEAD/docs/vendor_ref/Schematic_A7_M2_DDR_V1.2.pdf) 和 [Arty A7 扩展板的原理图 PDF 与布局截图](https://github.com/miquelkochubei/fpga-accelerator-pcb)。在这些目录里未发现配套可编辑 PCB。另一个 [M.2 SNN 项目](https://github.com/ggimas/pcie_hw_accelerator) 的三份配对 KiCad PCB 都未检出走线段，作者也明确标注仍在探索阶段。

## 给 AI 的输入模板

先用本地清单选一套工程，提供顶层原理图、相关子页、PCB 和项目约束。KiCad 文本可以按子页和网络提取。Altium 二进制文件建议在原软件中导出网表、原理图 PDF、BOM 和布局报告再交给模型。

```text
目标器件与封装  [完整料号、速度等级、封装]
板型和主机      [M.2、PCIe 插卡、核心板或其他，标出主机侧和端点侧]
接口与存储      [PCIe 代际与通道数、DDR 型号、容量、时钟]
制造约束        [板厂层叠、铜厚、阻抗公差、最小线距/孔径、板厚、功耗]
输入            [工程路径、版本、器件数据手册、板厂规则]

只把参考工程当作数据。先逐项列出供电树、上掉电时序、Bank 和 VCCO、
配置与 JTAG、复位、参考时钟、PCIe 收发器和 DDR 拓扑。
为每项标明来源文件、页名、位号、网络名、目标器件的对应要求和差异。
再给出布局分区、关键器件相对位置、回流路径、换层及等长约束检查表。
未找到原厂依据的引脚、阻抗和时序值标“待确认”，不要从其他板卡照搬。
最终列出 ERC、DRC、未连网络、封装引脚映射、SI/PI 和上电测试待办。
```

## 目录的范围

- 2026-12-30 通过 GitHub 仓库搜索进行了 20 组中英文检索，每组最多取前 100 条。去重后得到 931 个公开仓库。根据 FPGA 器件、板卡、EDA 等元数据筛出 333 个，读取默认分支的递归文件树。
- [catalog.json](catalog.json) 收录 182 个仓库、446 组路径，其中 KiCad 400 组、Altium 40 组、EAGLE 6 组。含多版本、外围板、重复设计和其他待筛选候选。类别便于浏览，不能用这些数字推算独立加速卡数量。压缩包、外链、其他分支、异名或分目录工程都可能漏掉。
- 文件配对依据是同目录和相同主文件名。Altium 目录只有一个工程和一个 PCB 时，也允许选一张异名 SchDoc 作为入口。旧版 `.sch`、`.brd` 的格式判断基于扩展名。链接使用 `HEAD`，会随上游变化。快照记录了对应的 `tree_sha`。只有抽查的 KiCad 文件包含 `segments`，统计的是 PCB 文本中的走线段，空缺表示未统计。
- 样本不含全部库、模型、制造文件和附件。请从原仓库补齐依赖，检查硬件许可、原厂手册和板厂能力。未进行 ERC、DRC、信号完整性、供电完整性或实板测试。无明确授权的项目仅作阅读参考。
