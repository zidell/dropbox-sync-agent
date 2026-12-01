# 충돌과 복구

## 동시 수정

원격 revision이 기준선과 달라졌는데 같은 로컬 경로도 바뀌었으면 로컬 내용을 다음 이름으로 이동한 후 원격 내용을 적용한다.

```text
name.local-conflict-YYYYMMDDThhmmssZ-device.ext
directory.local-conflict-YYYYMMDDThhmmssZ-device
```

원격에서 디렉터리를 지웠을 때 내부 로컬 변경이 하나라도 있으면 디렉터리 전체를 conflict 이름으로 이동한다.

## cursor reset

Dropbox가 `reset`을 반환하면 현재 원격 snapshot과 저장된 원격 기준선을 비교한다. 차이만 정상 원격 이벤트처럼 적용한 뒤 새 cursor를 저장한다. 로컬 상태 파일을 지우지 않는다.

## 종료와 네트워크 단절

- 원격·로컬 작업은 `pending`에 먼저 기록한다.
- 재시작과 원격 적용 실패 뒤에는 새 longpoll 이벤트가 없어도 pending을 재시도한다. 원격 파일이 그사이 다시 바뀌었으면 최신 metadata와 본문으로 갱신한 뒤 기준선을 마무리한다.
- longpoll 실패는 5초 후 재연결한다.
- 다시 연결하면 저장된 cursor부터 모든 변경을 따라잡으므로 연결이 끊긴 시간에 비례한 폴링 누락은 없다.
- 절전 때문에 데몬 루프가 멈췄거나 longpoll 연결이 끊겼으면 다음 연결 성공 시 원격 cursor catch-up과 로컬 metadata delta 비교를 함께 수행한다. 원격 전체 목록을 다시 받는 것은 Dropbox가 cursor reset을 요구할 때뿐이다.
- Dropbox가 429를 반환하면 응답 본문 또는 `Retry-After` 헤더의 대기 시간을
  그대로 지킨 뒤 같은 요청을 재개한다. 고정 간격 재시도로 제한 시간을
  연장하지 않는다.

## 와처 손실

bounded 채널 overflow 또는 와처 오류가 나면 전체 로컬 스캔과 cursor catch-up을 수행한다. 이는 복구 경로이며 정상 주기 작업이 아니다.
