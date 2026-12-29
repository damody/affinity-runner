# affinity-runner

Windows x64 獨立測試排程器，建議 Windows 11 或 Server 2022 以上。可單獨複製 target\release\affinity-runner.exe。從本專案目錄編譯可套用 .cargo/config.toml 的靜態 CRT 設定。

~~~bat
git clone https://github.com/damody/affinity-runner.git
cd affinity-runner
cargo +1.100.1 build --release --locked -j 8
target\release\affinity-runner.exe list
~~~

## 選核心

list 每列是一個邏輯 CPU。CPU 欄為 Processor Group:群組內編號。CORE 相同表示同一實體核心的 SMT 兄弟，L3 為共用三級快取編號，缺資料時顯示 -。NUMA 為 Windows CPU Set 回報的節點索引，CPU_SET 是 Windows ID。CORE 和 L3 由本工具依拓撲從 0 編號，換機或 BIOS 異動後請重查。

- core=0,2 選兩個實體核心及其所有 SMT 執行緒。
- l3=1 選整個快取群組。
- cpu=0:3,1:5 選兩個群組中的特定邏輯 CPU。先確認 list 有對應編號。

## 啟動與排程

以下為 cmd.exe 範例。輸出目錄必須尚未存在，父目錄須存在。工作目錄預設沿用啟動位置，相對路徑從啟動位置解析，建議測試程式使用絕對路徑。

~~~bat
target\release\affinity-runner.exe run core=0 run01 --cwd "." --timeout-ms 30000 -- cmd.exe /d /c echo ready
target\release\affinity-runner.exe batch example.json batch01
~~~

-- 之後直接傳給程式，不自動透過 shell。stdin 關閉。批次使用 UTF-8 無 BOM JSON，範例需至少兩顆實體核心。每項必填 exe、select，args 為字串陣列。repeat 預設 1，timeout_ms 省略時不限時。整批上限 100000 次。max_parallel 省略時只按核心衝突排隊。每次從前往後挑能執行的工作，允許後面的空閒核心先開工。指定不同 SMT 兄弟也要互等。只協調這次 batch，其他排程器與系統仍可用這些 CPU。

新程序以暫停狀態建立，先設定並讀回 Job Object 各群組硬限制，指派成功才恢復主執行緒。父層 Job、權限或 OS 不支援時會回報失敗。子程序通常繼承 Job，整個 Job 清空才釋放核心。由外部服務代啟的程序不在控制範圍。逾時終止整個 Job，關閉 runner 時已加入的工作也會隨 Job 關閉。沒有納管既有程序的子樹。

每次產生編號.stdout、編號.stderr 原始位元組，以及編號.json。results.json 依工作編號彙整命令、核心、開始時間、耗時、結束碼、逾時與錯誤。啟動失敗可能缺少串流檔。請留意參數會寫入紀錄。耗時包含啟動和等待子程序，不含排隊。約每 10 ms 輪詢，繁忙或啟動中可能更久，已完成的工作優先認列完成。適用排程，精密計時請用受測程式自身紀錄。

run 正常傳回主程序退出碼，逾時 124。batch 全成功為 0，有非零或逾時為 1。工具或啟動錯誤為 2。單項啟動失敗繼續其餘工作，無法持續監控或寫檔時整批中止。

## 已執行的程序

~~~bat
target\release\affinity-runner.exe show 1234
target\release\affinity-runner.exe show worker.exe
target\release\affinity-runner.exe plan worker.exe sets core=0,1 plan.json
target\release\affinity-runner.exe apply plan.json backup.json
target\release\affinity-runner.exe restore backup.json
target\release\affinity-runner.exe restore backup.json --apply
~~~

plan 僅預覽並新建計畫。檢查路徑、PID、建立時間和選擇後才 apply，寫入前新建備份，寫入後讀回。restore 預設只預覽。請只使用自己產生且未被修改的檔案。名稱須含 .exe 且唯一。PID 重用、目標設定不符或選取拓撲改變會拒絕操作。讀回異常時請先 show，工具不會強行覆蓋外部變更。Windows 不提供這些操作的跨程序交易鎖。

sets 修改程序預設 CPU Sets 偏好，支援跨群組。執行緒個別設定、硬限制與系統調度仍可影響實際位置。空陣列表示沒有程序預設偏好。單群組機器可用 plan 1234 hard core=0 hard.json 修改程序硬遮罩。多群組下 primary_mask_hex 只供參考，可能為零，無法藉其完整還原，故拒絕 hard，請用 run 啟動新工作。備份只還原所改的程序層設定，不保存個別執行緒遮罩。

## 常駐保留實體核心

~~~bat
affinity-runner.exe watch 1234 core=31 hard session01
affinity-runner.exe watch 1234 core=31 hard session01 --apply
affinity-runner.exe watch worker.exe core=31 hybrid session02 --apply
affinity-runner.exe watch 1234 core=31 hard session03 --only load.exe --apply
affinity-runner.exe recover session01 --apply
~~~

第一行只預覽。目標用 PID 或唯一檔名。即使指定 cpu 也會保留整顆實體核心含 SMT。--only 限制被排除的對象為指定 PID 或所有同名程序，省略會嘗試所有可操作的其他程序。請在私人可寫位置使用全新紀錄目錄，避免同時啟動互相衝突的監看。

每輪掃描後等待 500 ms，對新程序及重設回原值者重套，並驗證讀回。Ctrl+C、在紀錄目錄建立 STOP 檔案或目標退出會停止並嘗試還原。意外中斷後才使用 recover，僅讀取可信目錄。PID 重用、外部改成不同設定時會跳過還原。子程序可能繼承已限制的遮罩，工具只知道首次觀察到的狀態。

hard 在單群組系統或已明確縮小至單群組遮罩的程序使用硬綁。跨群組或遮罩無法完整還原時，目標會報錯，其他程序會跳過。hybrid 對這些程序改用 CPU Sets 偏好，不能保證排除。權限不足、關鍵程序、移除後沒有可用 CPU 等情況會跳過。監看期間請留意 skip。輪詢有時間差，無法排除中斷、核心工作或所有其他執行緒，也不會保留個別執行緒原有的遮罩。

## 排程預覽

~~~bat
affinity-runner.exe dry-run batch example.json out01
affinity-runner.exe dry-run run cpu=0:2,1:3 out02 -- worker.exe
~~~

只讀拓撲和設定，不建立輸出目錄或啟動工作。每次工作輸出一行 JSON，initial_start 表示首輪能否排入，busy_cores 為衝突的實體核心，parallel_limit_reached 為並行上限。假設首輪皆啟動成功，不預測完成順序或驗證執行檔及 Job 權限。

本版 recover 只接受含 watch-v2.lock 的本版紀錄。已完成項目以 .done 標記，請保留整個紀錄目錄。--only 數字 PID 必須已存在且身分相符。

授權條款見 [BSD 3-Clause](LICENSE)。
## Threadripper 共用 L3 常駐綁定與排除

~~~bat
affinity-runner.exe list-l3
affinity-runner.exe watch-l3 1234 l3=3 hybrid session03
affinity-runner.exe watch-l3 1234 l3=3 hybrid session03 --apply
~~~

list-l3 每行一組，列出實體核心、SMT 邏輯 CPU、NUMA 與各 Processor Group 遮罩。依 Windows 回報的共用 L3 判斷，不假定每組固定八核或等於一顆 CCD。也可將 l3=3 換成 core=31 或 cpu=0:62，自動擴展到該 CPU 共用的完整 L3。一次限一組，跨組選擇或沒有剩餘核心時拒絕。

第一個 watch-l3 僅預覽，第二個持續維持目標並排除其他可操作程序，包含新程序。可用 --only 指定排除範圍。每次掃描後等 500ms。目標退出、Ctrl+C 或紀錄目錄出現 STOP 時嘗試還原。每次請用新目錄。異常中止後使用 affinity-runner.exe recover session03 --apply。此版共用寫入鎖，部分還原失敗後會在 LOCALAPPDATA 保留待還原目錄索引。

hard 只接受能安全還原的硬遮罩。hybrid 對跨群組或無法確定原硬遮罩的程序採 CPU Sets 偏好。若程序已有硬限制，偏好無法突破。無權限、關鍵程序或排除後原遮罩無剩餘核心會跳過。查看 skip、hard、sets preference 訊息。無法保證系統獨佔。

### Windows x64 實測

測試機有兩個 Processor Group、64 個實體核心、128 個邏輯 CPU、8 組 L3。用 --only 限定自建探針，未變更其他使用者程序。

- hard 選 L3 3（核心 24–31，CPU 0:48–0:63）。新啟動的滿載探針排除後只取樣到 0:32–0:35。兩程序在第 5 秒自行重設遮罩，監看器重新套用並核對成功，停止後兩者還原。目標在重設至重套之間有 4 次組外取樣，輪詢無法阻止短暫偏離。
- 16 個保留邏輯 CPU 各取 8 秒的 Processor Time，平均 2.45%，包含目標和系統活動。此值不是逐執行緒追蹤。
- hybrid 指定 core=63，展開到 L3 7。兩個跨群組程序的 CPU Sets 分別為 16 與 112，讀回無交集，停止後還原。僅驗證偏好設定。
