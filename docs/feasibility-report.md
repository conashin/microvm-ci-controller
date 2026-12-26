# Firecracker 多 Repo Ephemeral CI Runner：可行性研究與架構規劃

日期：2026-12-25。狀態：已建置，CI-Gate 三層全過；尚未在 Intel / PVE 實機與 github.com 上驗證。runner 池與快照回收的設計見 [design.md](design.md)（取代本文 §9.1 的佇列描述），部署見 [operations.md](operations.md)。

標記：**[實測]** 本機跑過；**[文件]** 查過官方文件或原始碼；**[推論]** 未驗證。

## 1. 結論

**可行**，但原需求有兩處需要調整，且目標硬體上的行為目前無法在開發機驗證。

| # | 原設計 | 問題 | 建議 |
|---|---|---|---|
| 1 | L1 常駐一個共用 `buildkitd` | Dockerfile 的 `RUN` 在 L1 核心上執行，繞過 MicroVM 隔離；Repo 之間也讀得到彼此快取 **[實測]** | 每個 Repo 一台 **Builder MicroVM**，內跑 `buildkitd`，掛持久快取碟 |
| 2 | RustFS 依 `<owner>/<repo>/` 路徑隔離 | 路徑限定憑證讓「不存在的物件」回 403 而非 404，BuildKit S3 快取匯出失敗 **[實測]** | **每個 Repo 一個 bucket**，搭配短期 STS 憑證 |
| 3 | 目標 CPU 為 Ivy Bridge-EP | 不在 Firecracker 官方測試清單，且嵌套虛擬化效能未知 | 技術上無已知阻礙；先跑 preflight 與效能基準再上線 |

## 2. 需要您決定

**唯一會擋住實作的問題：對接 GitHub Actions 還是 Gitea？**

其他項目我已給預設值，您沒有意見就照做：

| 項目 | 預設 | 替代方案 |
|---|---|---|
| BuildKit 位置 | 每 Repo 一台 Builder MicroVM | (B) L1 上每 Repo 一個 rootless daemon；(A) 維持原設計單一共用 daemon |
| S3 佈局 | 每 Repo 一個 bucket | 單一 bucket（僅在 Repo 彼此完全信任時可行） |
| 信任模型 | 有 push 權限的人是可信的；**不支援外部 fork PR** | 支援 fork PR 需另做信任分層 |
| 開發工具鏈 | 全部走 Docker | 安裝 rustup 到使用者目錄 |

實作中需要但不急的資訊：PVE 可分給 L1 VM 的 RAM 與磁碟大小、區網網段、管理端 IP。
平台憑證（GitHub App / PAT 或 Gitea token）請勿貼在對話裡，屆時放到 L1 的檔案中。

## 3. 本機實測結果

環境：AMD 開發機、Docker、`/dev/kvm` 可讀寫、cgroup v2。所有測試都在隔離的容器內進行。

| 項目 | 結果 |
|---|---|
| Firecracker 1.19.0 + 核心 6.18.65 在 Docker 內啟動 | 通過，開機到關機約 2.9 秒，其中含一次被擋 ping 的 2 秒逾時（AMD，非目標硬體） |
| 唯讀 squashfs + 每 VM 稀疏 ext4 的 OverlayFS | 通過 |
| TAP + nftables：只放行服務 IP，擋掉 Host gateway | 通過 |
| MicroVM 內跑 `buildkitd` + runc，換一台 VM 後命中持久碟上的 layer cache | 通過 |
| RustFS 1.1.0：STS 臨時憑證跨 Repo 讀、寫、列、刪、複製 | 全部 403 |
| BuildKit S3 快取（每 Repo 一 bucket + STS），全新 daemon 之間命中 | 通過 |
| Rust（tokio、axum、rusqlite bundled、rustls）musl 靜態編譯 | 通過（static-pie） |
| 快照還原：同一快照開兩台複製機（各自 netns） | 約 110–120 ms 拿到工作（冷開機到就緒 1.1 秒）；亂數不同、時鐘可校正、可連網 |
| 快照回收：同一 slot 再還原 | 上一輪寫入的檔案不存在 |
| 實作後的 `selftest`（含啟動 Firecracker 與 guest 檢查） | 每輪約 0.5–0.7 秒（上面 110 ms 只量到 agent 回應） |
| 模擬 Ivy Bridge（`qemu-x86_64 -cpu IvyBridge`）執行 firecracker、jailer、buildkitd、buildctl、runc、rustfs、rc、Rust 範例 | `--version` 全部可執行（Rust 範例實際跑完）；RustFS 另由子代理跑過啟動與 PUT/GET；AVX2/BMI2 對照組如預期 SIGILL |

共用 `buildkitd`（預設網路模式）的實測：Repo B 的 `RUN` 讀到 Repo A 寫入 `--mount=type=cache` 的內容、連到 daemon 所在環境的 loopback 服務、呼叫得到 BuildKit API，且 client 可列出全部快取紀錄。改用 `--oci-worker-net=bridge` 可擋掉前兩項網路問題，但**快取仍然互通**。

模擬器只檢查實際執行到的指令路徑，不能取代在真機上的測試。

## 4. 架構

```
PVE 宿主 (kvm_intel nested=1)
└─ L1 VM: Alpine (cpu: host)
   ├─ controller (Rust, musl) ── 排隊 / 生命週期 / 憑證簽發
   ├─ RustFS  (10.255.0.1:9000, dummy 介面)
   ├─ netns vm-N     → Job MicroVM      (用完即丟)
   └─ netns build-R  → Builder MicroVM  (每 Repo 一台，閒置即關，快取碟保留)
```

Job MicroVM 只能連：自己 Repo 的 Builder、RustFS、公網。

磁碟：所有 VM 共享唯讀 `rootfs.ext4`，每台另掛一顆稀疏 ext4 當 OverlayFS 上層，任務結束直接刪除即回收。唯讀 ext4 開機與 squashfs + overlay 組合都實測過；ext4 + overlay 的完整組合留到 M1 驗證。

### 4.1 BuildKit 三方案比較

| | 隔離邊界 | 快取速度 | RAM | 未驗證項目 |
|---|---|---|---|---|
| A 共用 daemon | Repo 之間無 | 最佳 | 最低 | 無 |
| B 每 Repo rootless daemon (L1) | uid / userns，共用 L1 核心 | 佳 | 中 | Alpine 上的 rootless 與網路限制 |
| **C 每 Repo Builder VM（建議）** | **VM** | 佳（本地碟），但受嵌套虛擬化拖累 | 最高 | 目標硬體上的 I/O 效能 |

C 保留原本「Job VM 只跑 `buildctl`、遠端建置、快取跨 VM 持久」的設計，只是把遠端從 L1 行程換成 VM。`RUN --mount=type=cache` 的內容不會匯出到 S3，只有持久快取碟能保留它 [推論]。已實測的是同一台 guest 內 `buildctl` 經本機 socket 呼叫 `buildkitd`；**Job VM 經 TCP/mTLS 呼叫 Builder VM 尚未測試**，列入 M3 閘門。若效能基準不理想，退回 B。

### 4.2 版本鎖定

| 元件 | 版本 |
|---|---|
| Firecracker / jailer | 1.19.0（上游靜態執行檔） |
| Guest kernel | Ubuntu 24.04 generic 6.8.0（原訂 Firecracker CI 的 6.18.65；2026-12-26 改用，因為缺 netfilter 功能且無模組） |
| L1 | Alpine 3.24，`linux-virt` 6.18（Firecracker 測試過的宿主核心；最新的 3.25 已改用 7.3，不在清單內） |
| Guest userland | Ubuntu 24.04（原訂 Debian trixie slim；2026-12-26 改用，含 Docker） |
| BuildKit | 0.35.2（上游靜態版；Alpine 套件版本落後且有已知高風險漏洞 [文件]） |
| RustFS / rc | 1.1.0 musl / 0.1.40 |
| Rust | 1.100.1（`rust:1.100.1-alpine`；Alpine apk 的 rust 會動態連結，不可用） |

### 4.3 RustFS 注意事項 [文件]

- 專案很年輕（2026-09 才 1.0），安全公告密集。固定 ≥1.1.0，更新前看公告。
- 不要開 hard quota（刪除不回沖的未修 bug）與 versioning。
- 執行檔解開約 754 MB。
- bucket 內分 `buildkit/`、`deps/`、`staging/`、`artifacts/`。

## 5. 網路隔離策略

- 每台 VM 一個 netns，TAP 放在 netns 內，用 veth 路由到 root；不用 bridge。
- **整個取代** Alpine 預設的 `/etc/nftables.nft`（它的 `policy drop` 無法被另一張表的 accept 蓋過）。
- 防偽造來源 IP、丟棄所有 guest IPv6、封鎖 RFC1918 / CGNAT / link-local / 多播（涵蓋 PVE 與區網）。
- Guest 用公共 DNS，L1 不開 53。
- 控制器發現規則表不存在時拒絕開 VM（fail closed）。
- 建議在 PVE 層再加一道 VM 防火牆或 DMZ VLAN。

下列規則通過 `nft -c` 語法檢查，行為尚未測試：

```nft
flush ruleset
define WAN   = "eth0"
define SVC   = 10.255.0.1
define ADMIN = 192.168.1.10   # 範例，部署時替換
define BOGON = { 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16,
                 172.16.0.0/12, 192.0.0.0/24, 192.168.0.0/16, 198.18.0.0/15,
                 224.0.0.0/4, 240.0.0.0/4 }
table inet ci {
  set guest     { type ifname . ipv4_addr; }                  # 控制器增刪
  set buildpair { type ifname . ipv4_addr . inet_service; }   # job veth → 自己 repo 的 builder
  set deny4     { type ipv4_addr; flags interval; }           # 例如您的公網 WAN IP
  chain pre {
    type filter hook prerouting priority raw;
    iifname "fc*" meta nfproto ipv6 drop
    iifname "fc*" iifname . ip saddr != @guest drop
  }
  chain input {
    type filter hook input priority filter; policy drop;
    iif "lo" accept
    iifname "fc*" ip daddr $SVC tcp dport 9000 accept
    iifname "fc*" drop
    ct state invalid drop
    ct state established,related accept
    iifname $WAN ip saddr $ADMIN tcp dport 22 accept
  }
  chain forward {
    type filter hook forward priority filter; policy drop;
    ct state invalid drop
    ct state established,related accept
    iifname . ip daddr . tcp dport @buildpair accept
    iifname "fc*" oifname != $WAN drop
    iifname "fc*" ip daddr $BOGON drop
    iifname "fc*" ip daddr @deny4 drop
    iifname "fc*" tcp dport 25 drop
    iifname "fc*" oifname $WAN accept
  }
  chain nat {
    type nat hook postrouting priority srcnat;
    oifname $WAN ip saddr 10.200.0.0/16 masquerade
  }
}
```

Builder 另外用每 Repo 一組 mTLS 憑證，網路規則是第一道、憑證是第二道。

## 6. Rust musl 靜態編譯

- 在 `rust:1.100.1-alpine` 容器內編譯 `x86_64-unknown-linux-musl`，只需 gcc，不需 cmake。
- 主要相依：tokio、axum、hyper（經 Unix socket 呼叫 Firecracker API）、rusqlite `bundled`、rustls。網路規則直接呼叫 `ip` / `nft`。
- 閘門：`readelf` 不得有 INTERP / NEEDED；禁止 `target-cpu=native`；在模擬 Ivy Bridge 下跑測試。

## 7. Ivy Bridge-EP 嵌套虛擬化

- 不在官方測試清單；**不套用 CPU template** 就不會被拒絕（T2 / C3 template 會）[文件]。
- 找到的唯一同型號嵌套失敗案例是 Firecracker 0.11 / 核心 4.4 的舊版本，根因未確認 [文件]。
- 推論沒有 VMCS shadowing，I/O 與 context switch 密集的建置會明顯變慢 [推論]。沒有找到可引用的效能數字。
- 有一個未解的大量 vCPU 開機卡住問題，起步每台 ≤8 vCPU [文件]。
- L1 內建議 `kvm_intel nested=0`（快照版 VM 不能用 2M hugepages）；PVE 端 `balloon 0`。SMT 與 L1TF 緩解措施是安全換效能的取捨，預設不動。

部署包會附兩支 preflight：PVE 端檢查 `nested` / `ept` / `unrestricted_guest` 與 microcode；L1 端檢查 vmx、`/dev/kvm`、tun、cgroup v2。
**建議我在第一個里程碑就先交出 preflight 與最小開機測試**，您有空時在真機跑一次，避免最後部署才發現不能跑。

## 8. 平台選擇

| | GitHub Actions | Gitea |
|---|---|---|
| 適合 | 程式碼已在 GitHub | 願意自架 Git 伺服器 |
| 憑證注入 | JIT config（單次） | ephemeral runner 憑證檔 |
| 不開對外埠 | REST 輪詢 [推論]；或 scale set long-poll（官方用戶端為 Go，Public Preview） | 區網內直接 webhook |
| Guest runner | .NET，需 glibc | Go 靜態執行檔 |
| 維護 | runner 版本過舊會被拒絕註冊，**rootfs 至少每 30 天重建** | 無此限制 |
| Runner 層級 | 個人帳號只能 repo 層級；組織可用 org 層級 | instance / org / user / repo |

**建議 GitHub Actions**。自架 runner 目前仍免費；2025-12 宣布的收費已延後 [文件]。

共同限制：Guest 內沒有 Docker，所以 workflow 的 `container:`、`services:`、Docker 型 action、`docker/build-push-action` 都不能用，映像建置要改用 `buildctl`。公開 Repo 不應接自架 runner。

（2026-12-26 更新：guest 已內建 Docker，上述限制不再適用；Docker 快取隨 VM 丟棄。）

GitHub 版會同時做 webhook 接收（HMAC 驗證，需 tunnel 才能從外部打進來）與輪詢；預期只開輪詢也能運作 [推論]，M4 驗證。

若選區網內的 Gitea，它會落在防火牆的 RFC1918 封鎖範圍內，需要為 guest 開一條明確的例外規則。

## 9. 多 Repo 排隊與 CI-Gate

### 9.1 執行期

```
偵測排隊中的 job (webhook / 輪詢)
 → SQLite 佇列（重啟不遺失）
 → 取得 global + per-repo semaphore
 → 建 netns/TAP、overlay 碟、STS 憑證、JIT config；確保該 Repo 的 Builder 已啟動
 → 開機，經 MMDS v2 注入（不走 kernel cmdline）
 → 執行一個 job
 → guest 回報 + 向平台 API 查 conclusion（沒回報一律視為失敗）
 → 成功才把 staging/ 晉升為 artifacts/（由控制器做，guest 無寫入權限）
 → 銷毀 VM、回收碟與網路
任何階段超時 → 強制 kill 並記為失敗
```

VMM 的 exit code 不代表 job 結果。JIT runner 可能接到任何標籤相符的 job，控制器不能假設「這台 VM 一定跑那個 job」。

### 9.2 建置期（未全過就不產出部署包）

| 層級 | 內容 | 需要 KVM |
|---|---|---|
| T1 | fmt、clippy、單元測試（假 Firecracker socket）、shellcheck、靜態連結檢查、Ivy Bridge CPU 模擬、rootfs 內容檢查、netns 內的 nftables 放行/阻擋測試 | 否 |
| T2 | 開機、兩個 Repo 互相隔離（含從 `RUN` 內測）、BuildKit 與 RustFS 整合、超時熔斷、exit code、清理後無殘留 | 是 |
| T3 | 部署包附的 `acceptance.sh`，在真機 L1 上跑過才啟用接單 | 真機 |

T2 在本機是 AMD 上跑，**不能證明 Intel VMX 嵌套沒問題**，只有 T3 能。

Claude Code Cloud：文件顯示有 Docker 與 Rust，但沒有提到 `/dev/kvm` [文件]。T2 以開發機為準。

## 10. 實作藍圖

```
controller/   Rust 控制器
guest/        rootfs Dockerfile、PID 1、job/builder 兩種角色
l1/           Alpine 安裝、OpenRC 服務、nftables、RustFS 設定
ci-gate/      T1 / T2 / T3 測試
deploy/       preflight、打包、安裝腳本
versions.lock 所有下載物的版本與 sha256
```

| 里程碑 | 產出 | 通過條件 |
|---|---|---|
| M0 | 專案骨架、版本鎖定、preflight + 最小開機包 | 本機通過；建議您在真機跑一次 |
| M1 | kernel、rootfs、PID 1 | 開機與 overlay 測試 |
| M2 | 控制器：佇列、並發上限、VM 與網路生命週期、超時 | 單元測試 + 隔離 e2e |
| M3 | RustFS、STS、Builder VM、產物晉升 | 多 Repo 整合測試，含 Job VM 到 Builder VM 的 mTLS |
| M4 | 平台對接 | 假 API 測試；再用您指定的測試 Repo 跑真實 job |
| M5 | 部署包、L1 安裝腳本、acceptance | T1 + T2 全綠 |

推送到 PVE 的 L1 VM 會在部署包完成並經您同意後才做。

## 11. 主要風險

1. 目標硬體上嵌套效能或穩定性不如預期（中）。對策：M0 先在真機驗證；效能基準決定 C 或 B。
2. RustFS 成熟度（中）。對策：固定版本、只開內網、資料視為可重建快取；備案 SeaweedFS（未評估其 IAM/STS）。
3. Builder VM 吃 RAM（中）。對策：閒置關閉、限制同時運行數。
4. GitHub runner 強制更新（低，但持續）。對策：一鍵重建 rootfs 的腳本。

## 12. 主要來源

- Firecracker：[README](https://github.com/firecracker-microvm/firecracker)、[kernel policy](https://github.com/firecracker-microvm/firecracker/blob/main/docs/kernel-policy.md)、[prod host setup](https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md)、[jailer](https://github.com/firecracker-microvm/firecracker/blob/main/docs/jailer.md)、[issue #668](https://github.com/firecracker-microvm/firecracker/issues/668)、[issue #5744](https://github.com/firecracker-microvm/firecracker/issues/5744)
- BuildKit：[README](https://github.com/moby/buildkit)、[security advisories](https://github.com/moby/buildkit/security/advisories)、[rootless](https://github.com/moby/buildkit/blob/master/docs/rootless.md)
- RustFS：[releases](https://github.com/rustfs/rustfs/releases)、[advisories](https://github.com/rustfs/rustfs/security/advisories)、[STS](https://docs.rustfs.com/en/security-compliance/iam/sts)
- GitHub：[self-hosted runners REST](https://docs.github.com/en/rest/actions/self-hosted-runners)、[版本強制時程](https://github.blog/changelog/2026-06-12-github-actions-minimum-version-enforcement-timeline-for-self-hosted-runners/)與[其延期公告](https://github.blog/changelog/2026-09-28-self-hosted-runner-version-enforcement-date-has-moved/)
- Gitea：[runner registration](https://docs.gitea.com/runner/registration/)
- Claude Code Cloud：[cloud environments](https://code.claude.com/docs/en/cloud-environments)
