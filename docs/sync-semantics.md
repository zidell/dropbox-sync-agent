# 동기화 의미론

- 동기화 단위는 경로 하나이며 파일은 항상 전체 본문을 전송한다.
- 로컬 기준선은 종류·크기·수정시각, 원격 기준선은 Dropbox `rev`, `content_hash`, 종류·크기·서버 수정시각이다.
- 원격 cursor는 해당 page의 모든 이벤트를 적용한 뒤 전진한다. 중간 종료 시 같은 page를 다시 받아도 revision 비교로 중복 전송을 건너뛴다.
- 로컬 변경을 올리기 직전에 Dropbox metadata를 다시 읽는다. 저장된 revision과 다르면 업로드·삭제하지 않고 원격 변경을 먼저 반영하며 로컬 파일은 conflict 이름으로 보존한다.
- 원격 파일은 예약 suffix `*.cloud-storage-sync.tmp`로 전부 받은 뒤 hash를 검증하고 rename한다. Windows에서 실행 중인 파일이 삭제 공유를 허용하지 않아 rename할 수 없으면 `*.cloud-storage-sync.recovery`에 기존 본문을 보존한 뒤 같은 파일에 검증된 본문을 덮어쓰고 flush한다. 실패하면 복구 본문을 되쓰며, 와처와 스캐너는 두 내부 파일을 항상 무시한다. 기존 파일은 충돌 판단이 끝난 뒤에만 교체한다.
- 최초 설치는 로컬 동기화 루트가 비어 있을 때만 Dropbox 전체를 staging 디렉터리로 한 번 내려받는다. 내려받은 경로·종류·크기와 Dropbox snapshot이 일치하면 그 cursor와 로컬 metadata를 기준선으로 저장하고 staging 디렉터리를 동기화 루트로 전환한다.
- 최초 기준선 이후에는 전체 트리를 다시 병합하거나 전송하지 않는다. 원격은 저장된 Dropbox cursor 이후 이벤트만, 로컬은 저장된 종류·크기·수정시각과 현재 metadata의 차이만 처리한다.
- 빈 디렉터리도 동기화한다.
