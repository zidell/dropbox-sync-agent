# Windows 에이전트 실행 절차

1. `git status`, 현재 브랜치가 `main`인지 확인한다.
2. `client/scripts/setup-windows.ps1`을 PowerShell parser로 검사한다.
3. 최초 설정에서 사용자가 직접 입력해야 하는 Dropbox app key와 브라우저 OAuth 단계에서는 화면을 보이는 방식으로 넘긴다. App secret은 사용하지 않으며 token 값을 읽거나 출력하지 않는다.
4. 다음 명령으로 설치한다.

```powershell
& .\client\scripts\setup-windows.ps1
```

설치 스크립트는 WinGet `Links\rclone.exe`가 심볼릭 링크이면 실제 실행 파일 경로로 해석해 설정에 저장한다. 런타임도 기존 설정의 링크를 다시 해석하므로 Windows 오류 448로 rclone 실행이 막히지 않아야 한다.
기존 예약 작업을 갱신할 때는 작업 중지 후 같은 실행 경로의 프로세스가 완전히 사라진 것을 확인한 뒤 바이너리를 교체한다.

5. 작업과 프로세스를 확인한다.

```powershell
$Task = Get-ScheduledTask -TaskName cloud-storage-sync
$Info = Get-ScheduledTaskInfo -TaskName cloud-storage-sync
$Process = Get-CimInstance Win32_Process -Filter "Name = 'cloud-storage-sync-task.exe'"
$Task.State
$Info.LastTaskResult
$Process.ExecutablePath
```

작업은 `Running`, 결과는 `267009`(`0x41301`, 실행 중) 또는 `0`이어야 한다. 로그인 트리거 하나만 있고 반복 트리거는 없어야 한다.

6. 로컬 probe 파일과 Dropbox 쪽 probe 파일을 각각 만들어 양방향 즉시 반영을 확인한다. rclone 자식 실행 중 콘솔 창이 나타나지 않는지도 확인한다.

7. 보고할 때 빌드·예약 작업·양방향 왕복·콘솔 비표시·실측 지연을 구분해 적는다.
