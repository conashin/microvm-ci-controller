# 部署與操作

## 1. 前置（Proxmox VE）

宿主可以是 VM 或特權 LXC 容器，之後的步驟相同。**建議用 VM**：

| | VM（建議） | 特權 LXC |
|---|---|---|
| 隔離 | 逃出 MicroVM 的工作還隔著一台 VM | MicroVM 直接跑在 PVE 的 kernel 上；容器內的 root 形同 PVE 的 root |
| 虛擬化層數 | 兩層 | 一層，較快 |
| kernel | Alpine 自己的 | PVE 的；PVE 更新 kernel 後會自動重新 bake |

### 用 VM

1. 把部署包裡的 `preflight-pve.sh` 放到 PVE 上執行：`./preflight-pve.sh <VMID>`。
2. 建一台 Alpine 3.24 或 3.25 VM：CPU type `host`、關閉 balloon。
   兩版的安裝測試都通過；但 3.25 的 kernel 7.3 不在 Firecracker 測試過的清單內（3.24 是 6.18），求穩選 3.24。
   磁碟開啟 discard。RAM 要大於 `memory_budget_mib` 加上約 4 GB。
3. 建議再用 PVE 防火牆限制這台 VM 的對外連線（第二道防線）。

### 用特權 LXC

在 PVE 上以 `root@pam` 執行。ID、storage、bridge、容量換成您的；`--memory` 要大於 `memory_budget_mib` 加上約 4 GB。

```sh
pveam update && pveam available --section system | grep alpine-3.24
pveam download local alpine-3.24-default_20261105_amd64.tar.xz
pct create 101 local:vztmpl/alpine-3.24-default_20261105_amd64.tar.xz --hostname mvos \
  --ostype alpine --unprivileged 0 --features nesting=1 --dev0 /dev/kvm --dev1 /dev/net/tun \
  --cores 16 --memory 40960 --swap 0 --rootfs local-zfs:200 --net0 name=eth0,bridge=vmbr0,ip=dhcp --onboot 1
```

再把這兩行加到 `/etc/pve/lxc/101.conf`（有快照時要放在第一個 `[` 之前）：

```
lxc.cap.drop:
lxc.cap.drop: mac_admin mac_override sys_module sys_rawio sys_time
```

第一行清空 Alpine 容器預設收走的權限（jailer 需要其中的 `mknod`），第二行把真正危險的收回去。然後：

```sh
./preflight-pve.sh 101
pct start 101
pct push 101 mvos-0.6.0.tar.gz /root/mvos-0.6.0.tar.gz
pct enter 101
. /etc/profile                    # 在容器裡執行：pct enter 的 PATH 少了 /usr/local/bin；接著照第 2 節安裝
```

- `nesting=1` 是 jailer 切換 root（`pivot_root`）與建立網路 namespace 所需；AppArmor 仍然開著，不要改成 `unconfined`。
- PVE 的 `kvm_intel nested` 開著也無妨：job 預設看不到 CPU 的虛擬化功能，只有設了 `nested_virtualization` 的 pool 例外（見第 3 節）。
- 範本沒有 SSH 伺服器；`ADMIN_CIDR` 仍要填，之後裝了才用得到。

## 2. 安裝（L1 VM 或容器）

```sh
tar -xzf mvos-0.6.0.tar.gz && cd mvos-0.6.0
./preflight-l1.sh                 # 以 root 執行（提示字元為 #）；有 FAIL 就先處理
ADMIN_CIDR=192.168.1.0/24 ./l1/install.sh
```

`ADMIN_CIDR` 是防火牆啟用後仍可 SSH 進來的網段，設錯會把自己鎖在外面（改從 PVE console 修 `/etc/mvos/nft-vars.nft`）。

```sh
mvos-controller selftest
```

`selftest` 在這台機器上做一次快照，再連續還原 5 次，檢查寫入層已丟棄、時鐘已校正，且 guest 看不到 CPU 的虛擬化功能。
**失敗時**在 `/etc/mvos/mvos.toml` 的 `[global]` 加 `restore = "cold"` 再跑一次：行為相同，每個 runner 慢約 1 秒。

## 3. 設定 Repo

編輯 `/etc/mvos/mvos.toml`（範例內有註解）。token 檔與私鑰檔權限 600；token 檔只放 token 本身，`check-config` 會檢查。

- **GitHub**：fine-grained token，僅選需要的 Repo，權限 `Administration: Read and write`、`Actions: Read`。
  - **或用 GitHub App**（見下），不必定期更換 token；每個 Repo 在 `token_file` 與 `github_app` 之間擇一。
- **Gitea**：有該 Repo 管理權限的 access token。Gitea 在內網時，另外在 `/etc/mvos/nft.d/` 放行（見該目錄的 README）。

**改用 GitHub App**：

1. 在 GitHub 的 Settings → Developer settings → GitHub Apps 新增 App。名稱與 Homepage URL 自訂，取消勾選 Webhook 的 Active；
   Repository permissions 設 `Administration: Read and write`、`Actions: Read-only`；安裝範圍選 Only on this account。
   Repo 屬於組織時，App 要建在該組織底下。
2. 在 App 頁面記下 Client ID，按 Generate a private key 下載 `.pem`，放到 L1 的 `/etc/mvos/github-app.pem`（權限 600），其他副本刪除。
3. 在 App 的 Install App 頁面安裝到帳號，選 Only select repositories，勾選要用的 Repo。
4. 在 `mvos.toml` 把該 Repo 的 `token_file` 換成下面這行，再執行 `mvos-controller reload`。多個 Repo 可共用同一個 App。

```toml
github_app = { id = "Iv23li...", private_key_file = "/etc/mvos/github-app.pem" }
```

控制器用私鑰換取一小時有效的 token，到期前自動更新；每個 token 只能用在單一 Repo，權限也只有上面兩項。
私鑰能取得 App 所有安裝的權限，要當成密碼保管。更換私鑰不用重啟：先覆寫 `.pem` 檔，再到 GitHub 刪除舊的。
同一帳號下用 App 的 Repo 共用請求額度（至少每小時 5,000 次）。

```sh
mvos-controller check-config
rc-update add mvos-controller default
rc-service mvos-controller start
mvos-controller status            # 詳細記錄在 /var/log/mvos/controller.log
```

**改設定後**，依改動的內容擇一執行：

| 指令 | 適用 | 執行中的 job |
|---|---|---|
| `mvos-controller reload` | 新增、移除、修改 `[[repo]]`；`[global]` 的 `max_runners`、`memory_budget_mib`、`scale_down_delay_seconds`、`idle_max_age_minutes` | 不受影響 |
| `mvos-controller restart` | 所有設定 | 先跑完才重啟；等待期間不接新 job，新 job 在平台上排隊 |
| `rc-service mvos-controller restart` | 所有設定，立即生效 | **會中斷** |

- `reload` 只動有變更的 Repo：執行中的 job 用舊設定跑完，閒置的 runner 換成新設定的，其他 Repo 的 runner 保留。移除的 Repo 等 job 跑完才消失。
  新規格的快照先在背景做好才切換；設定有錯、快照做不出來時，維持原本的設定並顯示原因。
- `reload` 遇到它不能改的設定會拒絕，並提示改用 `restart`。`provider` 與 `api_url` 也屬於這一類。
- 換成另一個 token 檔或 App 時，舊的憑證要等執行中的 job 結束後再撤銷，否則讀不到那些 job 的結果。
- 進度與結果顯示在 `mvos-controller status`。`restart` 等待時若設定檔被改壞，會取消重啟並繼續以原本的設定運作。
- `reload` 後不再使用的快照，下次啟動時才刪除。

**更換 token 不用重啟**：先把新 token 寫進原本的 token 檔，再到平台撤銷舊的；舊 token 被拒絕（401）時，控制器會改用檔案裡的新 token。

Builder 會把用完的閒置記憶體還給 L1（guest 的 page cache 除外；閒置超過 `idle_timeout_minutes` 關機才全部釋放）。
若 builder 開機或 build 出現異常，可在 `[builder]` 設 `free_page_reporting = false` 關閉。

### 多 socket 主機（NUMA，實驗性）

在 `[global]` 加上 `numa = "auto"`，再執行 `mvos-controller restart`：每台 VM 會固定在單一 NUMA 節點的 CPU 上。預設 `"off"`。

- L1 是 LXC 時，容器要有 `cpuset` 控制器，並拿到多個節點的 CPU。L1 是 VM 時，PVE 要把 NUMA 拓樸交給它，否則只看得到一個節點。
- `mvos-controller status` 會列出各節點的 vCPU 數與每台 VM 所在的節點；沒有綁定時顯示原因。
- **未必較快**：實測中沒有變快，反而較慢。開啟前請先比較，沒有明顯改善就維持 `"off"`。
- 比較方法：`results.jsonl` 每筆都有 `node`（沒綁定為 `null`）與 `seconds`，開關各跑一段時間，再比較同一個 workflow 的耗時。

### 映像快取（pull-through mirror）

`[global] registry_mirror` 決定 job（`docker pull`、`container:`）與 Builder（`buildctl` 的 `FROM`）先去哪拉 **Docker Hub** 映像：

| 值 | 行為 |
|---|---|
| `"off"`（未設定時） | 直接連 Docker Hub |
| `"local"` | L1 上的 `mvos-registry` 服務；快取在 `/var/lib/mvos-registry`，保留 7 天 |
| `"http(s)://主機[:port]"` | 您自己的 mirror。區網位址請用 IP（guest 用公用 DNS），控制器會自動放行該 IP:port |

- 改完執行 `mvos-controller restart`。舊的遠端 IP 放行規則要 `rc-service nftables restart` 才移除。
- mirror 連不上時會退回直接連 Docker Hub。
- 只快取 Docker Hub；`ghcr.io` 等其他 registry 照舊直連。`docker/setup-buildx-action` 建立的獨立 builder 不會用到這個設定。
- 不要在 `/etc/mvos-registry/config.yml` 填上游帳密：該帳號的私有映像會讓所有 job 都拉得到。
- 本機快取只有時間上限沒有容量上限，留意磁碟。

### 巢狀虛擬化（job 裡開 VM）

給需要 `/dev/kvm` 的 job，例如 Android 模擬器、QEMU 測試。預設關閉，以 pool 為單位開啟：

```toml
  [[repo.pool]]
  label = "mvos-kvm"
  nested_virtualization = true
```

宿主的 KVM 也要開：

- **VM**：PVE 本來就要開（`preflight-pve.sh` 會檢查）；L1 上以 `NESTED=1 ADMIN_CIDR=… ./l1/install.sh` 重跑安裝。之後升級會沿用，`NESTED=0` 關閉。
- **特權 LXC**：由 PVE 的 `kvm_intel`（或 `kvm_amd`）模組參數 `nested` 決定，新版 kernel 預設就是開的。

設定後先跑 `mvos-controller selftest`：它會另外還原兩次，並在 guest 裡真的開一台小 VM。宿主沒開時，控制器會拒絕啟動並說明原因。

開啟前請先考慮：

- **隔離較弱**：這個 pool 的 job 能碰到宿主 kernel 的巢狀 KVM 程式碼，歷來有過逃逸漏洞；在 LXC 上那就是 PVE 的 kernel。只給信任的 repo 使用。
- **Firecracker 官方未測試**這種用法，也建議正式環境關閉。
- **速度**：宿主是 VM 時，job 裡的 VM 在第三層，中斷與缺頁會慢很多；LXC 少一層，較適合。
- job 裡的 VM 用的是 pool 的 `memory_mib`，要留足。
- Builder（`buildctl`）一律沒有 `/dev/kvm`；要在 build 過程用到就改用 job 內的 Docker。

## 4. 寫 workflow

```yaml
jobs:
  build:
    runs-on: mvos                 # 對應 [[repo.pool]] 的 label
    steps:
      - uses: actions/checkout@v4
      - run: make test
      - run: cp out/app.tar.gz "$MVOS_ARTIFACTS_DIR/"
      - run: buildctl build --frontend dockerfile.v0 --local context=. --local dockerfile=. $(mvos-cache-opts app)
```

| 指令 / 變數 | 用途 |
|---|---|
| `$MVOS_ARTIFACTS_DIR` | 放這裡的檔案，job 成功後才進 bucket 的 `artifacts/<runner>/` |
| `buildctl` | 自動連到本 Repo 的 Builder MicroVM |
| `mvos-cache-opts <名稱>` | S3 layer cache 參數 |
| `mvos-s3 object copy ./檔案 "cache/{bucket}/deps/…"` | 語言套件快取。本機路徑要以 `./` 或 `/` 開頭；job 只能寫 `deps/`，其他路徑會被拒絕 |

Guest 是 Ubuntu 24.04，內建 Docker（含 Buildx、Compose）、Node.js 26、gh、git-lfs、cmake 與 C/C++ 工具鏈、Python 3。
`container:`、`services:`、Docker 型 action 可用。有 `/dev/kvm` 的 pool，容器要加 `--device /dev/kvm`。Docker 的映像與快取隨 VM 丟棄，每個 job 重新下載；
要跨 job 的層快取，用 `buildctl`（連到 Builder），推到 registry 加 `--output type=image,name=…,push=true`。
要加套件就改 `guest/Dockerfile` 後重建部署包。

## 5. 查結果與排錯

- `mvos-controller status`：控制器狀態、各 pool 的 runner 與排隊數、平台連線錯誤、最近 5 個結果。
  控制器沒在跑或卡住時，結束碼不是 0，可直接給監控用。同樣的資料在 `/var/lib/mvos/status.json`。
- `/var/lib/mvos/results.jsonl`：每個 job 的閘門結果（`passed`、`conclusion`、`timed_out`）。
- `/var/log/mvos/*.log` 每週、`results.jsonl` 每月由 logrotate 輪替（`/etc/logrotate.d/mvos`；太大時提早，每天檢查一次）。
- `/var/lib/mvos/logs/s<slot>.log`：各 slot 最近一台 VM 的序列埠輸出。
- **Runner 一啟動就退出**：`/var/log/mvos/controller.log` 會印出 `the runner quit without running a job` 和它最後的輸出；
  該 pool 會逐步退避重試。留下的 offline 註冊由控制器自動刪除。
- **網路中斷**：不需要重啟控制器（重啟會中斷執行中的 job）。讀不到排隊清單時沿用上次的結果，最多 10 分鐘；待命的 runner 連續離線 5 分鐘就換新。
  斷線時正在跑 job 的舊註冊會被 GitHub 拒絕刪除（`currently running a job`），等平台判定該 job 結束後自動刪除；想快一點就在平台上取消那個 run。
  控制器每次查詢要在 30 秒內讀完，連線很慢時先用 `curl -so /dev/null -m 60 -w '%{speed_download}\n' https://api.github.com/meta` 確認速度。
- **達到平台的請求上限**：`status` 會顯示 `rate limit reached; asking again in …s`。控制器在那之前不再對該 repo 發出請求，之後自動恢復；執行中的 job 不受影響，但這段時間結束的 job 讀不到結果，會記為未通過。
- **`the App is not installed on …`**：到 App 的 Install App 頁面，確認已勾選該 Repo。
- `mvos-controller cleanup`：清掉異常中斷留下的 VM 與網路（服務停止時使用）。

## Guest 環境

Job 在 Ubuntu 24.04 加它自己的 kernel（6.8 generic）上執行，工具清單在 `guest/Dockerfile`，`modprobe` 可用。
AppArmor 是關閉的。要更新 kernel：改 `versions.lock` 的三個 `kernel-*` 行（版本必須一致），重跑 CI-Gate。

## 6. 升級

GitHub 會拒絕太舊的 runner，**至少每 30 天**更新一次：用自動更新的 PR（見 repo 的 `README.md`），或執行 `deploy/update.sh actions-runner` 後重跑 `ci-gate/gate.sh`。新版發布後，在 L1 上解開部署包再跑一次 `install.sh`（會停止控制器、更新、再啟動；執行中的 job 會中斷，設定檔保留）。
rootfs、kernel、Firecracker 或 CPU（例如改了 VM 的 CPU type 或 flags）改變後，控制器啟動時會自動重新 bake，並刪除不再使用的舊快照。

### 自動更新

預設關閉。在 `mvos.toml` 加上：

```toml
[update]
install = false        # false：只通知；true：自動安裝
# check_hours = 24     # 多久查一次
# idle_minutes = 5     # 連續多久沒有 job 才安裝
# max_wait_hours = 72  # 等超過這麼久，就不再接新 job
```

- `install = false`：有新版時，`mvos-controller status` 會顯示 `update: <版本> is available`。
- `install = true`：
  1. 背景下載新版與目前的版本，並驗證簽章，不影響執行中的 job。
  2. 所有 repo 連續 `idle_minutes` 分鐘沒有執行中或排隊的 job 時，停止控制器並安裝；這段時間進來的 job 會在平台上排隊。
  3. 跑 `selftest` 並確認控制器能啟動，才恢復接 job；否則退回原本的版本，這一版不再重試。
- 一直沒有空檔時，超過 `max_wait_hours` 就不再接新 job，等執行中的跑完再安裝，**不會中斷 job**。
- 紀錄在 `/var/log/mvos/update.log`，失敗原因也會顯示在 `status`。要重試失敗的版本：刪除 `/var/lib/mvos/update/failed`，再重新啟動控制器。
- 手動更新：依序執行 `mvos-update check`、`mvos-update fetch <版本>`、`mvos-update apply <版本>`。`apply` 會中斷執行中的 job。
- `/var/lib/mvos` 需有 15 GiB 可用空間。第一次會從 Alpine 的 community 套件庫安裝 `cosign`。

開啟前請先考慮：這等於讓這個 repo 的發布流程以 root 在主機上執行程式。簽章只證明部署包出自這個 repo 對應 tag 的 CI；能推 tag 的 GitHub 帳號若被盜，仍擋不住。退回只還原程式與映像，不還原資料。
