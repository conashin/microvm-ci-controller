# 設計：Runner 池、快照回收、GitHub / Gitea

接續 [feasibility-report.md](feasibility-report.md)。本文件是實作依據。

## 決定

- 平台：GitHub Actions 為主，同一套控制器支援 Gitea Actions。
- 每 Repo 一台 Builder MicroVM、每 Repo 一個 S3 bucket（已確認）。
- 範例設定的 4（pool 的 `max`）與 8（全域 `max_runners`）是上限，不是常駐數量；常駐數量由 `min_idle` 決定（已確認）。
- L1 宿主以 VM 為主，也支援特權 Alpine LXC（見下）。
- 排隊以平台本身的 job 佇列為準，控制器只做「期望狀態 vs 實際狀態」調和，**不另存 SQLite 佇列**。重啟時清掉孤兒資源後重建池子。

## Runner 池

每個 Repo 可有多個 pool（不同規格用不同 label），workflow 以 `runs-on: <label>` 指定。

| 設定 | 意義 |
|---|---|
| `min_idle` | 平常保留、已向平台註冊、等工作的 runner 數 |
| `max` | 此 pool 最多同時存在的 runner 數（含忙碌中） |
| `vcpus` / `memory_mib` / `disk_gib` | 每台 MicroVM 規格 |
| `job_timeout_minutes` | 超過就強制銷毀 |
| `nested_virtualization` | job 可用 `/dev/kvm`（預設關，見「巢狀虛擬化」） |

全域另有 `max_runners` 與 `memory_budget_mib`。資源不足時，**排隊中的 job 優先於暖機保留量**：其他 pool 的閒置 runner 會被回收讓位。

### 先排先做

名額不夠時，跨所有 Repo 與 pool 由**建立時間最早的 job**先取得 runner（平台 API 的 job `created_at`，不是 push 的時間）。

- 只決定「下一台 runner 給哪個 pool」。同一個 pool 內由哪個 job 接走 runner，仍由平台決定，控制器無法指定。
- 已經啟動、正要接 job 的 runner 不會為了更早的 job 被撤換，以免反覆開關。
- 較早的 job 因記憶體不足放不下時，較晚的小 job 可先用剩下的空間；但它等滿 10 分鐘後，就停止放行較晚的 job，把空間留給它。
- 達到 pool 的 `max`，或因連續失敗而暫停的 pool，不會擋住其他 job。
- 某個 Repo 一次排入大量 job 時，會依序占用名額；要保留空間給其他 Repo，就調低它的 `max`。

## 快照與回收

```
bake（每種規格一次，在目標機上執行）
  冷開機 → agent 就緒、尚無任何憑證 → Pause → 完整快照 (mem + vmstate + scratch 碟)

每一輪
  複製快照當下的 scratch 碟 → 載入快照 (mem 以 MAP_PRIVATE 共享)
  → 寫入 MMDS（時間、單次憑證、S3、環境變數）→ runner 註冊並等待
  → 執行一個 job → VM 結束 → 丟棄 scratch 碟與記憶體變更 → 回到第一步
```

唯讀層 `rootfs.ext4` 與快照檔永不被 guest 修改；每一輪的所有寫入都被丟棄。

限制：

- 快照必須在**產生它的同一台機器、同一組軟體**上載入，所以不放進部署包，安裝時在 L1 上 bake。
- kernel、rootfs、Firecracker 版本、規格、boot args、L1 kernel 版本、CPU（型號、flags、microcode）任一改變就重新 bake（以雜湊判斷）。
- 快照功能官方只支援測試清單內的 CPU，Ivy Bridge 嵌套下未驗證。`restore = "cold"` 可改為每輪冷開機，行為相同、只是慢約 1 秒。
- 快照版 VM 不能用 2M hugepages。
- 實測（AMD 開發機上的 `selftest`）：兩層虛擬化時，還原約 0.1–0.2 秒，加上 guest 端檢查約 0.6–0.9 秒。在三層巢狀的安裝測試 VM 裡，還原約 0.08 秒，但 guest 端檢查要 8–10 秒（其中切換使用者約 2 秒、HTTPS 約 1.5 秒），推測是巢狀加深後的缺頁成本。目標機的數字需在目標機量。

## Builder 記憶體

Builder 冷開機時掛一個 `amount_mib = 0` 的 virtio-balloon 並開啟 free page reporting（`[builder] free_page_reporting`，預設開）：
guest 回報閒置頁面，Firecracker 把它們從自身 RSS 丟掉。只歸還閒置頁面，guest 的 page cache 仍佔用；要全部釋放仍靠閒置關機。
Runner 不掛（快照裝置狀態不變，且用完即丟）。

## Guest 映像檔

Ubuntu 24.04，工具清單在 `guest/Dockerfile`。`dockerd` 在快照前就啟動，還原後立即可用；
`/var/lib/docker` 與 `/var/lib/containerd` bind mount 到 scratch 碟（overlay 不能疊在 overlay 上），所以隨 VM 丟棄。
Builder 以核心參數 `mvos.builder` 開機，跳過這整段暖機。

### Guest kernel

Ubuntu 24.04 的 generic kernel（6.8），連同 `linux-modules` 與 `linux-modules-extra`，以確切版本鎖在 `versions.lock`。
`vmlinux` 由 `guest/build-rootfs.sh` 從同一批套件解出，所以一定跟映像檔裡的模組相符。
原先用的 Firecracker CI kernel 沒有可載入模組，也缺 `table inet`、masquerade、reject、log 等 netfilter 功能。

- 沒有 udev：`vmgenid`、`virtio_rng`、`overlay` 由 `mvos-init` 指名載入；其他模組由 kernel 或工具按需載入。
- `apparmor=0`：啟用的話映像檔要另外帶 profile，Docker 與非特權 namespace 才能用。
- 6.8 不在 Firecracker 官方測試的 guest 版本清單內，以 `selftest`（含快照還原、vmgenid、防火牆功能）驗證。
- **中斷成本**：這顆 kernel 是 1000 Hz（原本的是 250 Hz）。兩層虛擬化下實測可用（Ivy Bridge L1 上運算慢約 5%）；
  三層下 guest CPU 幾乎全耗在中斷上，無法使用。`deploy/guest-bench.sh` 可在主機上量測。
- 因此 CI-Gate 的 Alpine VM 安裝測試（三層）改用 `versions.lock` 的 `vmlinux-test`（6.18）開 guest，只驗證安裝、重開機與升級；
  出貨的 kernel 由兩層的 selftest、端對端測試與 LXC 安裝測試驗證。「出貨 kernel + Alpine 宿主 VM」由安裝後的 `selftest` 確認。

## 映像快取

`registry_mirror` = off / local / URL。local 是 L1 上的 CNCF distribution（proxy 模式，唯讀、只收公開映像），只開在服務位址 `10.255.0.1:5000`。
位址經 MMDS 在還原後傳入：job VM 寫 `daemon.json` 後對 dockerd 送 SIGHUP（不必重做快照），Builder 寫進 `buildkitd.toml`。

## 網路

每個 slot 一個 netns。所有複製機內部完全相同（`tap0`、`172.16.0.2`），在 netns 內 SNAT 成該 slot 的唯一位址：

```
guest 172.16.0.2 ── tap0 172.16.0.1 [netns mvN] up0 10.200.x.2 ── veth fcN 10.200.x.1 [root]
```

主機防火牆對轉送的 TCP SYN 做 MSS clamp（`rt mtu`）。Guest 的 MTU 是 1500；上行鏈路較小時（PPPoE、VPN、隧道），不 clamp 會讓大封包無聲遺失（開發機上 guest 連 GitHub 的 TLS 握手因此逾時）。

## L1 在特權 LXC 裡

同一個部署包與 `install.sh`，差別只有：

- **kernel 模組歸 PVE 管**：安裝腳本偵測到 `container=lxc` 就不碰模組，改以 `preflight-l1.sh` 實際試做 jailer 需要的事（建裝置節點、`pivot_root`、掛載）。
- **cgroup**：容器看到的 cgroup 根其實是一般 cgroup，有行程在內就不能把 cpu、memory 控制器交給子層，VM 上限會設不起來。
  控制器啟動時先把根裡的行程移到 `init` 子層再開啟（`controller/src/cgroup.rs`）。真正的根沒有 `cgroup.type` 檔，所以 VM 上不做任何事。
- **權限**：PVE 對 Alpine 容器預設收走 `mknod`，要在設定檔放行；AppArmor 維持 PVE 產生的設定檔加 `nesting=1`。
- **測試**：CI-Gate 在 Docker 容器裡裝 Ubuntu 的 LXC 來模擬 PVE，容器範本是 Proxmox 官方的，設定值照 PVE 的產生規則寫；kernel 是測試機自己的，須開啟 AppArmor。沒有在真正的 PVE 上測過。
  不再多包一層 VM：GitHub 的機器在三層虛擬化下速度差異可達十倍以上，慢到 BuildKit 內部的期限都會逾時。

## 巢狀虛擬化

Firecracker 不會自行隱藏 CPU 的虛擬化功能：宿主的 KVM 開著 `nested`，guest 就拿得到。0.1.9 以前在 LXC 上（PVE 預設開），每個 job 都能開 VM。
0.2.0 起由每個 pool 決定：

- **預設遮掉**：冷開機時以 `/cpu-config` 清除 CPUID 的 VMX（leaf `0x1` ECX bit 5）與 SVM（leaf `0x80000001` ECX bit 2），Builder 也一樣。
  這不只是藏起來：KVM 依 guest 的 CPUID 決定是否接受 VMXON / EFER.SVME。CPUID 存在快照裡，所以是否開啟屬於快照規格（`Flavor`）的一部分。
- **開啟時**：agent 在還原**之後**才載入 `kvm_intel` / `kvm_amd`。Firecracker 的快照不含 KVM 的巢狀狀態與 VMX MSR，bake 時載入的話，還原後可能不一致。
- **宿主檢查**：有 pool 要用而宿主的 `nested` 沒開，控制器（與 `check-config`、`selftest`）直接報錯，不讓 job 到執行時才發現。
- **驗證**：`selftest` 與 CI-Gate 在 guest 裡以 `guest/kvm-check` 開一台最小的 VM；端對端測試另外在 job 的 Docker 容器裡用 QEMU 開 Linux，並確認一般 pool 載入不了 KVM。

## NUMA（實驗性）

`[global] numa = "auto"`（預設 `"off"`）讓每台 VM 只在一個 NUMA 節點的 CPU 上執行，避免 vCPU 跨 socket 遊走。

- **節點**：每輪讀 `/sys/devices/system/node`，與容器的 `cpuset.cpus.effective`、`cpuset.mems.effective` 取交集，所以容器的 CPU 範圍改變也會跟上。
  只有一個節點或沒有 `cpuset` 控制器時不綁定，原因顯示在 `status`。
  只有記憶體、沒有 CPU 的節點，併入距離最近的 CPU 節點計算；距離相同時併入記憶體最少的（有些韌體會把某個 socket 的大部分記憶體列成這種節點）。
- **選擇**：先排除 CPU 數或記憶體放不下的節點，再選 vCPU 對 CPU 比例最低的；Builder 所在節點的比例只高出 0.25 以內時，優先選它。都放不下就不綁定，不讓 job 多等；選中的節點 vCPU 已多於 CPU、而其他節點較空時也不綁定。
- **只綁 CPU，不綁記憶體**：Linux 預設從執行緒所在的節點配置記憶體，滿了才用別的節點。若再設 `cpuset.mems`，該節點用完時 kernel 會直接砍掉 VM。
- **不綁定個別 vCPU，也不搬動執行中的 VM**：runner 用完即丟，新的 VM 自然流向較空的節點。
- **尚無證據顯示較快**：實測反而較慢，所以預設關閉。可能的原因是閒置的 Builder 仍以全部 vCPU 計入所在節點，runner 因此擠到其他節點。
- **限制**：快照分頁由多台 VM 共用，留在最先讀入它的節點；Firecracker 不會把拓樸告訴 guest；控制器看不到宿主上其他 VM 的 CPU 負載。

## 狀態查詢

控制器每輪把狀態寫進 `status.json`（先寫暫存檔再改名），`mvos-controller status` 只讀檔：不開監聽埠，也不碰控制器的鎖。

## 改設定而不中斷 job

`mvos-controller reload` / `restart` 先檢查設定檔，再以 SIGHUP / SIGUSR1 通知控制器，結果從 `status.json` 讀回。

- **每個 runner 保有啟動時的設定**（自己的 `Arc<Shared>`），所以換設定不影響執行中的 job。控制器只改變「想要哪些 runner」。
- **離開中的 pool**：被移除或規格改變的 pool 以 `max = 0` 留在清單尾端，不收新 job，最後一個 runner 結束後才刪除。只改 `max`、`min_idle` 時沿用原本的 runner。
- **Builder 的 slot 跟著 Repo**，不再等於它在設定檔裡的順序：憑證綁定 slot 的位址，順序變動不能影響還在使用的 Builder。
- **先備妥再切換**：bucket 與新規格的快照在背景完成後才換上新設定，任何一步失敗就維持原狀。做快照的 VM 也計入 `memory_budget_mib`。
- **不能熱重載的部分**（儲存、Builder、webhook、更新、映像路徑等）在啟動時只建立一次，改動會被拒絕，要用 `restart`。
- **`restart` 在原行程 `exec` 自己**，而不是結束後由 supervise-daemon 拉起：重啟次數不會累積到它的上限，手動執行時也能用。

## 主機與 Guest 的通訊

不開任何監聽埠。

- **主機 → guest：MMDS v2**，key 為 `mvos`。快照內不含 MMDS 資料。

```json
{"mvos":{"v":1,"now":1798187000,"role":"job","name":"mvos-3-1a2b3c","provider":"github",
  "jit":"<base64>", "gitea":{"runner_file":"…"},
  "s3":{"endpoint":"…","region":"…","bucket":"…","access_key":"…","secret_key":"…","session_token":"…"},
  "builder":{"addr":"tcp://…:1234","ca":"…","cert":"…","key":"…"},
  "env":{"KEY":"VALUE"}}}
```

- **Guest → 主機：序列埠**，行首 `@@mvos ` 後接 JSON。事件：`ready`、`job-started`（含 `run_id`）、`exit`（含 `code`）。
  序列埠內容來自不可信的工作，只當提示；job 成敗一律向平台 API 查證。

## 查證 job 結果

| 平台 | 比對方式 |
|---|---|
| GitHub | hook 回報 `run_id`，查該 run 的 jobs，且 `runner_name` 必須是本 runner。hook 檔名必須以 `.sh` 結尾，否則 runner 拒絕執行、job 直接失敗 |
| Gitea | 以 `runner_id` 比對。Gitea 在 ephemeral runner 跑完後就刪除它，job 的 `runner_name` 變成 null |

查不到明確的 `success` 一律視為未通過。

## 產物閘門

job 內寫到 `$MVOS_ARTIFACTS_DIR` 的檔案，在 runner 結束時上傳到該 Repo bucket 的 `staging/<runner 名稱>/`。控制器查到該 runner 的 job `conclusion == success` 才搬到 `artifacts/<runner 名稱>/`。

Job 的憑證可讀整個 bucket，但只能寫 `buildkit/`、`deps/` 和自己的 `staging/<runner 名稱>/`：
否則同時執行的 job 可以改掉別人待交付的檔案或 `gate/` 判定，憑證在 VM 結束後最長還有 12 小時效期。

Guest 內的 `rc` 只能透過 `RC_HOST_<alias>` 環境變數帶 STS session token（`rc alias set` 不收 query 參數），`mvos-s3` 已處理。
