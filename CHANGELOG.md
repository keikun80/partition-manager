# Changelog

## 0.1.2 — 2026-11-30

- 릴리스를 GitHub Actions에서 소스로부터 빌드해 게시 (서명 준비 포함, 아직 서명 없음)
- README에 코드 서명 정책과 개인정보 처리 문구 추가
- 기능 변경 없음

## 0.1.1 — 2026-11-30

- 제품 이름을 **inhauslab Partition Manager**로 변경
  - 실행 파일: `exfat-grow.exe` → `partition-manager.exe`, `exfat-grow-gui.exe` → `partition-manager-gui.exe`
  - GUI 기본 저널 폴더: `%LOCALAPPDATA%\partition-manager\journals`
    (0.1.0에서 중단된 작업의 저널은 예전 폴더 `%LOCALAPPDATA%\exfat-grow\journals`에 있습니다)
- 기능 변경 없음. 0.1.0이 만든 저널도 그대로 `recover`에 쓸 수 있습니다.

## 0.1.0 — 2026-11-30 (exfat-grow)

첫 릴리스.

- exFAT 볼륨을 파티션 바로 뒤의 빈 공간까지 확장 (최대 또는 지정 크기)
  - FAT 여유가 충분하면 단순 확장, 부족하면 클러스터 힙을 옮기는 FAT 재배치
  - 할당 비트맵 확장, NoFatChain 파일 처리, BAD 클러스터 보존
- 실행 취소 저널(다른 디스크에 저장)과 `recover` 명령으로 중단된 작업 복원
  - 작업 중에는 볼륨이 RAW로 보여 반쯤 바뀐 상태로 마운트되지 않음
- GPT/MBR 파티션 테이블 확장, 볼륨 잠금·마운트 해제
- 명령줄 도구 `exfat-grow`: list, info, check, plan, extend, recover
- GUI `exfat-grow-gui`: 디스크 맵, 계획 미리보기, 진행률, 복구 화면, 관리자 권한 재실행, 이미지 파일 모드
- 검증: 이미지 기반 테스트와 크래시 매트릭스, 실제 VHD에서 GPT 4K / MBR 32K / GPT 512B 클러스터 종단 간 테스트(크래시 지점 13곳 복구 포함)
