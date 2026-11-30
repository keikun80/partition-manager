# 코드 서명 설정 (SignPath Foundation, 무료)

오픈소스 프로젝트용 무료 서명입니다. 서명자는 "SignPath Foundation"으로 표시됩니다.

## 1. 저장소 쪽 준비 (완료)
- README의 **Code signing policy** 섹션: 필수 문구, 팀 역할, 개인정보 처리 문구
- `.github/workflows/release.yml`: `v*` 태그를 push하면 GitHub 호스팅 러너에서 테스트 → 빌드 → (설정돼 있으면) SignPath 서명 → zip 패키징 → GitHub Release
- exe의 제품명(`inhauslab Partition Manager`)과 제품 버전(Cargo 버전)이 모든 빌드에서 일정함

## 2. 직접 해야 하는 일
1. GitHub 계정(keikun80)에 **2단계 인증(MFA)** 을 켭니다. SignPath 조건입니다.
2. https://signpath.org/apply 에서 신청합니다.
   - 저장소: https://github.com/keikun80/partition-manager
   - 라이선스 MIT, 이미 릴리스됨(v0.1.0, v0.1.1), 네트워크 통신 없음
   - 승인 여부와 기간은 SignPath Foundation 재량입니다.
3. 승인되면 SignPath 계정이 생깁니다. SignPath 계정에도 MFA를 켭니다.
4. SignPath 웹에서:
   - Trusted build system에 **GitHub.com** 을 추가하고 프로젝트에 연결
   - 프로젝트의 artifact configuration을 아래 XML로 설정
   - signing policy(예: `release-signing`) 확인, 승인자를 본인으로 지정
   - 서명 요청 권한(submitter)이 있는 사용자의 API 토큰 발급
5. GitHub 저장소 Settings → Secrets and variables → Actions:
   - Secret `SIGNPATH_API_TOKEN`
   - Variables `SIGNPATH_ORGANIZATION_ID`, `SIGNPATH_PROJECT_SLUG`, `SIGNPATH_SIGNING_POLICY_SLUG`

## 3. Artifact configuration
워크플로는 두 exe를 GitHub 아티팩트(zip)로 올립니다.

```xml
<?xml version="1.0" encoding="utf-8"?>
<artifact-configuration xmlns="http://signpath.io/artifact-configuration/v1">
  <zip-file>
    <pe-file path="partition-manager.exe">
      <authenticode-sign/>
    </pe-file>
    <pe-file path="partition-manager-gui.exe">
      <authenticode-sign/>
    </pe-file>
  </zip-file>
</artifact-configuration>
```

SignPath Foundation은 제품명·제품 버전 메타데이터 제한을 요구합니다. 승인 후 SignPath가 안내하는 방식
(artifact configuration의 메타데이터 제한)으로 제품명 `inhauslab Partition Manager`를 지정하세요.

## 4. 릴리스 절차 (설정 후)
1. `Cargo.toml`의 버전과 `CHANGELOG.md`를 올리고 커밋
2. `git tag -a vX.Y.Z -m "..."` → `git push origin vX.Y.Z`
3. Actions가 서명 요청을 보내면 SignPath 웹(또는 메일)에서 **승인**
4. 서명된 zip이 GitHub Release로 올라갑니다

SignPath 설정 전에도 같은 절차로 서명 없는 릴리스가 만들어집니다.
