# FAT32 확장(grow) 방법론 조사 결과와 구현 계획

## Context
exFAT 확장(1~5단계)은 끝났고 실제 VHD와 GUI에서 검증했다. 다음 범위는 NTFS, FAT32, FAT16이다(docs/plan-more-filesystems.md). 이 문서는 사용자가 요청한 "FAT32 사이즈 조절 방법론" 조사 결과를 정리하고, exfat-grow 구조에 맞춘 FAT32 grow 설계를 제안한다.

조사 출처:
- Microsoft FAT32 사양 fatgen103 v1.03 (원문 PDF를 읽음)
- Microsoft fastfat 드라이버 공개 샘플: Windows-driver-samples/filesys/fastfat의 fsctrl.c, verfysup.c, fat.h
- GNU parted 3.8의 libparted/fs/r/fat: resize.c, context.c, calc.c, clstdup.c (fatresize와 GParted가 이 코드를 쓴다)

## 1. 조사 결과

### 1-1. 사양에서 확장에 영향을 주는 규칙 (fatgen103)
- **배치 순서**: 예약 영역(BPB_RsvdSecCnt, 보통 32) → FAT × NumFATs(보통 2) → 데이터 영역. FAT32에는 고정 루트 영역이 없다.
  - `FirstDataSector = Rsvd + NumFATs × FATSz32`
  - 클러스터 N의 위치 = `(N−2) × SPC + FirstDataSector`
- **FAT 종류는 클러스터 수로만 정해진다**: 4085 미만은 FAT12, 65525 미만은 FAT16, 그 이상은 FAT32. 확장하면 클러스터 수가 늘기만 하므로 FAT32는 FAT32로 남는다.
- **FAT 엔트리는 28비트다**: 상위 4비트는 예약이며 쓸 때 보존해야 한다.
  - EOC는 0x0FFFFFF8 이상, BAD는 0x0FFFFFF7, 빈 클러스터는 0이다.
  - 0x0FFFFFF7이 할당 가능한 번호가 되면 안 되므로 CountofClusters ≤ 0x0FFFFFF5로 제한한다.
- **FATSz는 필요보다 커도 된다**: FAT는 엔트리 CountofClusters+1에서 끝난다. 그 뒤의 남는 섹터는 "내용을 가정하지 말 것, 포맷 시 0으로 채울 것"이라고 되어 있다. → 단순 경로가 가능하다.
- **TotSec32가 파티션보다 작아도 정상**이다. 반대로 파티션보다 크면 심각한 손상이다. → exFAT 때처럼 파일 시스템을 먼저 키우고 파티션은 마지막에 늘리는 순서를 그대로 쓸 수 있다.
- **FSInfo** (섹터 1): 시그니처는 0x41615252, 0x61417272, 0xAA550000이다.
  - Free_Count(오프셋 488)와 Nxt_Free(492)는 힌트일 뿐이다. 0xFFFFFFFF는 "알 수 없음"을 뜻한다.
- **백업 부트 영역**: BkBootSec=6에서 3섹터(6~8)다. FSInfo 사본(7)도 여기에 포함된다. 모든 부트 섹터의 510~511바이트는 0x55AA다.
- **FAT[1]의 상위 비트**: 0x08000000은 ClnShut(1이면 clean), 0x04000000은 HrdErr다.
- **BPB_ExtFlags 비트 7**: 1이면 미러링이 꺼져 있고, 비트 0~3이 가리키는 FAT만 활성이다.
- **디렉터리 엔트리**:
  - 첫 클러스터는 FstClusHI(오프셋 20)와 FstClusLO(26) 두 필드로 나뉘어 저장된다.
  - `.`은 자기 자신, `..`은 부모를 가리킨다. 부모가 루트면 FAT32에서도 `..`은 0이다.
  - 볼륨 레이블과 LFN 엔트리의 클러스터는 0이다.
  - LFN 체크섬은 8.3 이름으로만 계산하므로 클러스터 번호를 바꿔도 영향이 없다.
  - 루트 디렉터리에는 `.`/`..`가 없다.
- **BPB_RootClus**: 보통 2다. 사양은 "루트를 옮기는 유틸리티는 가능하면 첫 정상 클러스터에 두라"고 권고하지만 필수는 아니다.

### 1-2. Windows fastfat 동작 (공개 샘플 기준이며, 현재 fastfat.sys와 다를 수 있음)
- **FatIsBootSectorFat 검사가 마운트 여부를 거의 결정한다.** FAT 내용은 마운트할 때 검증하지 않는다. 검사 항목은 다음과 같다.
  - jump 바이트가 E9/EB/49인지
  - BytsPerSec이 128~4096의 2의 거듭제곱인지
  - SPC가 1~128의 2의 거듭제곱인지
  - Rsvd≠0, NumFATs≠0
  - TotSec가 0이 아닌지
  - `SectorsPerFat==0 && (LargeSectorsPerFat==0 || FsVersion!=0)`이면 FAT가 아니라고 판정
  - media 바이트가 유효한지
  - FAT32에서 미러링이 꺼져 있지 않은지
- 공개 샘플 코드에서는 0x55AA 시그니처를 검사하는 부분이 보이지 않았다.
- **FAT32 판정**: `IsBpbFat32 = (BPB_FATSz16 == 0)`. 즉 클러스터 수가 아니라 BPB 형태로 판정한다.
- **FSInfo**: NT 계열은 Free_Count를 읽지 않는다("NT will never look at this information"). 마운트할 때 FAT를 스캔해 빈 클러스터를 센다.
- **dirty 표시**: 부트 섹터 0x41(CurrentHead)의 비트 0x01이 NT 방식이고, FAT[1]의 clean 비트는 DOS 방식이다. 드라이버는 두 가지를 모두 갱신한다.
  - dirty 상태로 마운트되면 플래그만 세우고, 이후 autochk 대상이 된다.
- ⇒ **작업 중단 표시 후보**: FAT32 BPB의 **FSVer(오프셋 42)를 0이 아닌 값으로** 바꾸면 FatIsBootSectorFat가 거부한다. 따라서 볼륨이 RAW로 보여야 한다.
  - 사양도 "버전이 다르면 드라이버는 마운트하지 말고, 디스크 유틸리티는 손대지 말 것"이라고 한다. 그래서 다른 도구가 중간 상태를 "수리"하는 위험도 막는다.
  - exFAT의 EXFATGRW와 같은 역할이다. jump 바이트를 0으로 만드는 것보다 의미가 분명하다.
  - **실제 VHD에서 RAW로 보이는지 반드시 실험으로 확인해야 한다.**

### 1-3. 기존 도구: GNU parted의 FAT resize (fatresize와 GParted가 사용)
- **방식**: 새 파일 시스템 레이아웃 전체를 다시 계산하고(`fat_calc_resize_sizes`), `fat_calc_align_sectors`로 새 클러스터 격자를 옛 격자에 맞춘다.
  - 데이터 영역의 이동량은 반드시 클러스터 크기의 배수다(`sector_delta % cluster_sectors == 0`이 아니면 BUG).
  - 이렇게 하면 대부분의 클러스터는 물리 위치를 그대로 두고 번호만 바뀐다(`map_static_fragment`).
- **옮기는 클러스터**:
  - 새 메타데이터 영역과 겹치거나 범위를 벗어나는 클러스터
  - **디렉터리는 항상** 새 빈 공간에 복제한다(`needs_duplicating`).
  - 옮긴 위치는 `remap[]` 표에 기록한다.
- **이후 순서**: 새 FAT 생성 → 디렉터리 트리를 재귀로 돌며 모든 엔트리(`.`/`..` 포함)의 첫 클러스터를 다시 매핑 → FAT 기록 → 부트 섹터 재생성 → FSInfo 재생성.
- FAT16↔FAT32 변환과 클러스터 크기 축소도 지원한다. 클러스터 크기를 키우는 것은 지원하지 않는다.
- **충돌 안전성은 없다.** 저널이 없다. 원본 데이터와 메타데이터를 덮기 전에 복제부터 한다는 점만 있다.
- ⇒ **exfat-grow의 exFAT 재배치("힙을 k 클러스터만큼 밀고 c→c−k로 번호를 다시 매김")와 같은 방법이다.** 여기에 우리 쪽 장점인 undo 저널, 중단 표시, 크래시 매트릭스를 더하면 parted보다 안전하다.
- 그 밖의 도구: Windows 자체(디스크 관리, diskpart)는 FAT32 확장을 지원하지 않는다. 상용 파티션 관리 도구는 내부 방식이 공개되어 있지 않다.

## 2. 제안 설계 (FAT32 grow)

### 계획 계산
- `newCC = floor((newTotSec − FDS) / SPC)`
- `needFat = ceil((newCC + 2) × 4 / BPS)`
- **단순 경로**: `Rsvd + NumFATs × needFat ≤ FDS`이면 데이터 영역은 그대로 두고 FATSz32만 키운다.
  - 이때 FAT 사본 2개가 모두 자리를 옮긴다: 2번째 FAT의 시작 위치 = Rsvd + FATSz'.
  - 그래서 단순 경로라도 FAT 두 사본 전체를 다시 써야 한다. 기존 FATSz가 이미 충분하면 TotSec, FSInfo, 부트 섹터만 고친다.
- **재배치 경로**: 데이터 시작을 k 클러스터만큼 민다. `FDS' = FDS + k × SPC`이고, 클러스터 c는 c−k가 된다.
  - newCC와 needFat이 서로 영향을 주므로 수렴할 때까지 반복 계산한다. exFAT의 plan.rs와 같은 루프다.
  - `NumFATs × FATSz'`가 `FDS' − Rsvd`와 딱 맞지 않으면 나머지는 **RsvdSecCnt를 늘려 흡수**한다. 예약 섹터 중 부트와 백업 외의 공간은 쓰이지 않는다.
  - 이렇게 하면 클러스터 정렬이 항상 유지된다. FATSz'는 필요보다 커도 된다.
- **제한**: newCC ≤ 0x0FFFFFF5, newTotSec ≤ u32::MAX(512B 섹터에서 2TiB).

### 실행 단계와 순서
**Prepare 단계** (기존 볼륨이 쓰지 않는 영역만 건드림)
1. 클러스터 2..k+1 중 사용 중인 것을 확장된 새 공간의 빈 클러스터로 복사한다.
   - 루트 디렉터리(보통 클러스터 2)는 재배치하면 항상 옮겨진다.

**Commit 단계** (모든 쓰기 전에 원본을 저널에 기록)
1. **중단 표시**: 백업 부트 섹터(6)와 주 부트 섹터(0)의 FSVer를 0x4752 같은 0이 아닌 값으로 쓴다.
2. **디렉터리 다시 쓰기**: 모든 디렉터리 클러스터의 짧은 엔트리마다 FstClusHI/LO를 매핑한다.
   - `.`과 `..`도 매핑하되, `..`=0은 그대로 둔다.
   - 삭제된 엔트리(0xE5), LFN, 볼륨 레이블은 건너뛴다.
   - 옮겨진 디렉터리는 새 위치에 쓴다.
3. **새 FAT 구성**: 인덱스와 값을 모두 매핑하고, 엔트리 상위 4비트는 원래 값을 보존한다.
   - BAD 표시는 유지한다. 새로 생긴 영역은 0이다.
   - FAT[0]과 FAT[1]은 그대로 둔다.
   - NumFATs개 사본에 같은 내용을 기록하고, 남는 섹터는 0으로 채운다.
   - 미러링이 꺼져 있으면 활성 FAT를 원본으로 삼는다.
4. **FSInfo** (섹터 1과 7): Free_Count는 다시 계산하고, Nxt_Free는 0xFFFFFFFF로 둔다.
5. **부트 섹터 갱신**: TotSec32, FATSz32, RootClus, RsvdSecCnt를 바꾸고 FSVer를 0으로 되돌린다.
   - 백업 영역(6~8)을 먼저 쓰고, **주 섹터 0을 맨 마지막에** 쓴다.
6. 마지막 확인(post-check)을 한 뒤 파티션을 확장한다. 기존 exfat-app 흐름 그대로다.

### 사전 점검 (거부 조건)
- FSVer≠0이면 거부한다. 단, 우리 중단 표시이면 recover로 안내한다.
- dirty 상태이면 거부하고 chkdsk를 먼저 하도록 안내한다. 대상은 0x41 비트 0, FAT[1]의 ClnShut=0, HrdErr=0이다.
- NumFATs가 1이나 2가 아니면 거부한다.
- 클러스터 크기가 64KiB를 넘으면 거부한다.
- 검사를 통과하지 못하면 거부한다:
  - 교차 연결(cross-link)이나 잘못된 체인
  - 미러링이 켜져 있는데 FAT 사본끼리 다름
  - 디렉터리 크기가 2MiB를 넘음
- **경고**: 절대 섹터 주소에 의존하는 부트로더 파일이 옮겨질 영역에 있으면 경고한다(LDLINUX.SYS 등 syslinux 계열).
  - Windows의 VBR과 EFI는 파일 시스템을 해석해서 읽으므로 문제가 없다.
  - ESP(EFI 시스템 파티션)도 대상이 될 수 있다.

## 3. 코드 구조 (기존 코드 재사용)
- **새 모듈** `crates/core/src/fat/`: boot.rs(BPB, FSInfo, 백업), table.rs(28비트 엔트리, 여러 사본), dir.rs(짧은/LFN 엔트리 순회), volume.rs, check.rs, mkfs.rs(테스트용, Windows와 같은 레이아웃: Rsvd 32, FAT 2개, 루트 2), grow/plan.rs, grow/exec.rs
- **그대로 재사용**:
  - `crates/core/src/device.rs`의 BlockDevice와 SubDevice
  - `crates/core/src/journal.rs`
  - `crates/core/src/grow/tx.rs`의 Transaction, PendingWrite, Stage, apply 훅
    - 파일 시스템 공통 모듈로 옮기거나 `pub` 재노출로 공유한다.
- **app 연동**:
  - `crates/app/src/ops.rs`가 첫 섹터로 파일 시스템 종류를 판별해 처리를 나눈다. 현재는 `Volume::open`을 직접 호출하는데, 이를 `FsKind`별 미리보기, 확장, 복구로 나눈다.
  - `PreviewKind`에 FAT32 계획을 추가한다.
  - `crates/app/src/disks.rs`의 `fs_name`에 "FAT32 (interrupted)"(FSVer 표시)를 추가하고, `growable()`을 확장한다.
- **복구**: 저널 형식은 같다. FSVer 표시 때문에 RAW로 보이는 볼륨을 recover가 받아들이도록 한다(exFAT의 EXFATGRW 처리와 같은 방식).

## 4. 검증
- **core 단위/통합 테스트** (mkfs 이미지):
  - 단순 경로, 재배치 경로
  - 조각난 파일, 깊은 트리, LFN, BAD 클러스터
  - 미러링이 꺼진 볼륨, 512B와 4K 섹터
  - 클러스터 크기 512B / 4K / 32K
  - 거의 가득 찬 볼륨
  - 크래시 매트릭스: N번째 쓰기 후 중단 → 첫 커밋 쓰기 이후에는 마운트되지 않아야 함 → recover 후 원상 복구
- **실험 (사용자가 관리자 권한으로 실행)**: VHD의 FAT32 볼륨에서 FSVer를 0이 아닌 값으로 바꿨을 때 Windows가 RAW로 보이는지, 되돌리면 정상으로 마운트되는지 확인한다. 이 결과에 따라 중단 표시 방식을 확정한다.
- **E2E**: `scripts/e2e-vhd.ps1`에 `Format-Volume -FileSystem FAT32` 시나리오를 추가한다.
  - 예: 64MiB/512B 클러스터, 256MiB/4K, 1GiB/32K
  - 각 시나리오에서 크래시 지점과 recover, chkdsk, 파일 해시를 확인한다.
- 마지막으로 GUI로 FAT32 파티션을 선택해 확장해 본다.
