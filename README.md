# inhauslab Partition Manager

Windows용 파티션 관리 도구입니다. 현재는 exFAT 파티션을 **데이터를 지우지 않고** 바로 뒤의 빈(할당되지 않은) 공간까지 늘리는 Windows용 도구입니다.
Windows 디스크 관리와 `diskpart extend`는 NTFS·ReFS만 확장할 수 있어서 exFAT는 늘릴 수 없는데, 이 도구가 그 일을 합니다.

- GUI(`partition-manager-gui.exe`)와 명령줄(`partition-manager.exe`)을 함께 제공합니다.
- FAT 영역이 모자라면 클러스터 힙을 옮기는 **FAT 재배치**까지 자동으로 처리합니다.
- 모든 덮어쓰기는 **실행 취소 저널**에 먼저 기록되므로, 중간에 전원이 꺼져도 원래 상태로 되돌릴 수 있습니다.

> ⚠️ 디스크 구조를 직접 고치는 도구입니다. 시작 전에 중요한 데이터는 반드시 백업하세요.

## 요구 사항

- Windows 10 / 11 (x64)
- 실제 디스크를 다룰 때는 관리자 권한
- 대상 파티션 **바로 뒤**에 할당되지 않은 공간
  (앞쪽 공간이나 떨어진 공간으로는 늘릴 수 없습니다. 필요하면 디스크 관리에서 뒤쪽 파티션을 먼저 정리하세요.)
- 실행 취소 저널을 둘 **다른 디스크**의 저장 공간 (보통 수 MB 이하)

설치는 필요 없습니다. 압축을 풀고 실행하면 됩니다. VC++ 재배포 패키지도 필요 없습니다.

## GUI 사용법

1. `partition-manager-gui.exe`를 실행합니다. 관리자 권한이 아니면 상단 배너의 **관리자 권한으로 다시 실행**을 누르세요.
2. 디스크 맵에서 exFAT 파티션(파란색)을 클릭합니다. 늘어날 공간이 초록색으로 표시되고 계획 미리보기가 나옵니다.
3. 크기(최대 또는 직접 입력)와 저널 위치를 확인합니다.
   기본 저널 위치는 `%LOCALAPPDATA%\partition-manager\journals`이며, 대상이 시스템 디스크(C:가 있는 디스크)라면 다른 디스크로 바꿔야 합니다.
4. **확장…** → 백업 확인 체크 → **확장 시작**.
   작업 중에는 볼륨이 잠깐 마운트 해제되고 창을 닫을 수 없습니다.

이미지 파일(`.img`)에 든 exFAT 볼륨도 상단의 **이미지 파일** 모드에서 같은 방식으로 늘릴 수 있습니다(관리자 권한 불필요).

## 명령줄 사용법

```powershell
partition-manager list                                   # 디스크, 파티션, 파티션 뒤 빈 공간
partition-manager check  --disk 1 --part 2               # 읽기 전용 일관성 검사
partition-manager plan   --disk 1 --part 2               # 무엇을 할지 미리보기 (쓰기 없음)
partition-manager extend --disk 1 --part 2 --journal D:\grow.jnl
partition-manager extend --disk 1 --part 2 --size 500G --journal D:\grow.jnl --yes
```

| 옵션 | 설명 |
|---|---|
| `--disk N --part M` | 대상 (번호는 `list`에서 확인) |
| `--image FILE [--offset BYTES]` | 디스크 대신 이미지 파일 대상 |
| `--size max\|64G\|…` | 새 볼륨 크기, 기본값 `max` |
| `--journal FILE` | 실행 취소 저널 (대상과 다른 디스크) |
| `--dry-run` | 기록할 내용만 나열하고 종료 |
| `--force-dismount` | 열린 파일이 있어도 강제로 마운트 해제 |
| `--yes` | 확인 질문 생략 |

## 중단되었을 때 복구

확장 도중 전원이 꺼지거나 프로그램이 강제 종료되면, 볼륨은 Windows에서 **RAW(포맷되지 않음)** 로 보입니다.
반쯤 바뀐 상태로 마운트되어 손상되는 것을 막기 위한 의도된 동작입니다.

- **포맷하라는 Windows 안내는 무시하세요.** 포맷하면 데이터가 사라집니다.
- GUI: 실패 화면의 **지금 복구**, 또는 **중단된 작업 복구** 섹션에서 저널 파일을 선택합니다.
- 명령줄:
  ```powershell
  partition-manager recover --disk 1 --part 2 --journal D:\grow.jnl
  ```

복구하면 확장 전 상태로 정확히 되돌아갑니다. 그 뒤 다시 확장하면 됩니다.

## 지원하지 않는 경우

- exFAT 외 파일 시스템 (NTFS·FAT32 지원은 계획 중)
- TexFAT(FAT 2개), dirty 플래그나 미디어 오류 플래그가 켜진 볼륨 → 먼저 `chkdsk X: /f`
- 동적 디스크, 저장소 공간(Storage Spaces), BitLocker로 잠긴 볼륨
- 파티션 시작 위치를 앞으로 옮기는 확장
- 축소

## 동작 방식 (요약)

1. 볼륨을 잠그고 마운트 해제한 뒤 일관성을 검사합니다.
2. 늘어난 클러스터 수에 맞게 FAT·할당 비트맵을 키웁니다. FAT 여유 공간이 부족하면 클러스터 힙 시작을 뒤로 밀고 클러스터 번호를 다시 매기며, 겹치는 데이터는 새 공간으로 먼저 복사합니다.
3. 덮어쓰는 모든 섹터는 저널에 원본을 기록·플러시한 다음에 씁니다. 첫 기록 때 부트 섹터에 작업 중 표시를 남기고, 주 부트 섹터를 맨 마지막에 써서 표시를 지웁니다.
4. 파일 시스템을 다시 검사하고, 마지막으로 파티션 테이블을 확장합니다.

자세한 설계는 [docs/](docs/)를 참고하세요.

## 빌드

```powershell
cargo build --release            # target\release\partition-manager.exe, partition-manager-gui.exe
cargo test
.\scripts\package.ps1            # dist\ 에 배포용 zip 생성
.\scripts\e2e-vhd.ps1            # (관리자) VHD로 실제 디스크 종단 간 테스트
```

## Code signing policy

Free code signing provided by [SignPath.io](https://about.signpath.io), certificate by [SignPath Foundation](https://signpath.org).
(서명은 SignPath Foundation 승인 후 릴리스부터 적용됩니다.)

- 릴리스 바이너리는 이 저장소의 GitHub Actions([release.yml](.github/workflows/release.yml))가 GitHub 호스팅 러너에서 소스로부터 빌드하고, 서명 요청은 승인자가 하나씩 확인한 뒤에만 서명됩니다.
- Committers and reviewers: [keikun80](https://github.com/keikun80)
- Approvers: [keikun80](https://github.com/keikun80)

### Privacy policy

This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

이 프로그램은 네트워크 통신을 하지 않습니다. 디스크와 사용자가 지정한 저널 파일에만 읽고 씁니다.

## 라이선스

MIT — [LICENSE](LICENSE) 참고.
