# 보안

- 데스크톱 OAuth는 PKCE public client로 동작하며 Dropbox app secret을 생성·저장·배포하지 않는다.
- OAuth token은 OS 사용자 전용 설정 폴더에 저장하고 로그, 오류 본문, 명령행, Git에 넣지 않는다.
- rclone 자식에는 remote별 환경변수로 공개 app key와 OAuth token을 넘기며 전용 rclone 설정에는 credential을 저장하지 않는다.
- longpoll endpoint는 Dropbox 설계상 cursor만 받고 인증하지 않지만 cursor 자체도 로그에 출력하지 않는다.
- API 오류 본문은 최대 2 KiB만 표시하며 요청 Authorization이나 로컬 token 파일 내용은 포함하지 않는다.
- 설정 스크립트는 기존 파일을 덮어쓰지 않는 최초 병합과 양방향 검사를 통과한 뒤 런타임을 전환한다.
