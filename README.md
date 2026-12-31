# image-viewer

Rust로 만든 작고 빠른 Windows 이미지 뷰어.  
GPU 드라이버나 무거운 UI 툴킷 없이 순수 Win32 창으로 동작합니다(사진 한 장 기준 메모리 약 43 MB, 실행 후 50 ms 이내 표시).

## 주요 특징

- **빠른 반응성**: 저해상도 미리보기 우선 표시, 방향 고려 나선형 미리 읽기, GC 없는 일정한 프레임
- **폭넓은 형식**: JPEG, PNG/APNG, WebP, GIF, AVIF, HEIC, JPEG XL, TIFF, BMP, ICO, QOI, TGA, PNM, DDS, EXR, HDR, SVG, 카메라 RAW, 압축파일(ZIP/CBZ · 7z/CB7), ICC 색 관리
- **HDR · 광색역 지원**: 10/12비트 PQ·HLG AVIF, PNG `cICP`, Ultra HDR JPEG(게인맵), 부동소수점 이미지(EXR · Radiance HDR · float JPEG XL)의 톤매핑 및 Windows HDR 모니터 하이라이트 출력, Windows 모니터 ICC 프로필 기반 Display P3·Adobe RGB 광색역 색 관리
- **편집 및 변환**: 회전, 뒤집기, 자르기, 크기 변경, 밝기·대비·채도·감마 보정, 실행 취소/다시 실행, 확장자 바로잡기(`Ctrl+E`), 폴더 [일괄 변환](#일괄-변환)(`Ctrl+B` / `iv convert`), 지금 보는 파일만 같은 옵션으로 변환(`Ctrl+Shift+B`)
- **Windows 통합**: 무설치 포터블 실행, 연결 프로그램·탐색기 썸네일 원클릭 등록(관리자 권한 불필요), 한국어/English 지원

## 설치

요구 사항: **Windows 10 (1703+) / Windows 11 64비트(x64)**. Visual C++ 재배포 패키지나 별도 런타임이 필요 없습니다.

### 포터블 실행

[GitHub Releases](https://github.com/soira237-risu/image-viewer/releases)에서 `image-viewer-<버전>-x86_64-windows.zip`을 받아 원하는 폴더에 풀고 `image-viewer.exe`를 실행합니다.

### 설치 스크립트 (권장)

zip 안에 포함된 [`install.ps1`](scripts/install.ps1)을 실행하면 관리자 권한 없이 현재 사용자에 설치하고, 시작 메뉴 · 설정 > 설치된 앱 · 연결 프로그램 · 탐색기 썸네일까지 한 번에 등록합니다.

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1                  # 푼 zip 설치 또는 최신 버전 업그레이드
powershell -ExecutionPolicy Bypass -File install.ps1 -Version v0.10.0  # 특정 버전 설치
powershell -ExecutionPolicy Bypass -File install.ps1 -Uninstall       # 제거
```

### 선택 코덱 (HEIC · 카메라 RAW)

HEIC/HEIF와 RAW는 Windows 이미지 코덱(WIC)을 사용하므로 Microsoft Store 확장이 필요합니다. 나머지 형식(AVIF · WebP · JPEG XL 등)은 내장 디코더로 바로 열립니다.

| 형식 | 필요한 Microsoft Store 확장 |
|---|---|
| HEIC / HEIF | **HEIF 이미지 확장** + **HEVC 비디오 확장** |
| 카메라 RAW (CR2·CR3·NEF·ARW·DNG 등) | **Raw 이미지 확장** |

## 업그레이드

- **설치 스크립트 사용 시**: `install.ps1`을 다시 실행하면 설정을 유지한 채 최신 버전으로 교체합니다.
- **포터블 사용 시**: 실행 중인 뷰어를 닫고 `image-viewer.exe`, `iv.exe`, `image_viewer_thumbs.dll`을 새 파일로 덮어씁니다. 설정(`%APPDATA%\image-viewer`)은 그대로 유지됩니다.
- 새 버전 확인은 설정(`F2`) > 일반의 **업데이트 확인** 버튼 또는 `image-viewer --check-update`로 할 수 있습니다.

## 주요 단축키

한글 입력 상태(IME)에서도 한 글자 단축키가 그대로 동작합니다. 전체 단축키와 키맵 설정은 앱 내 `F1` 또는 [상세 가이드](docs/GUIDE.md#전체-단축키와-키맵)를 참고하세요.

| 키 | 동작 |
|---|---|
| `Ctrl+O` / 끌어다 놓기 | 파일·폴더·압축파일 열기 |
| `→`, `Space` / `←`, `Backspace` | 다음 / 이전 이미지 (누르고 있으면 빠른 넘김) |
| `F` / `1` / 더블클릭 | 창에 맞춤 / 100% / 맞춤 ↔ 100% |
| 휠 / `Ctrl+휠` | 확대·축소 (설정에서 사진 넘기기로 전환 가능) |
| `R` / `L` / `H` / `V` | 회전 / 좌우·상하 뒤집기 |
| `Shift+드래그` → `C` | 영역 선택 및 자르기 |
| `E` / `Ctrl+Z` / `Ctrl+Y` | 편집 패널 / 실행 취소 / 다시 실행 |
| `Ctrl+S` / `Ctrl+Shift+S` | 저장 / 다른 이름으로 저장 |
| `Ctrl+B` / `Ctrl+Shift+B` / `Ctrl+E` | 일괄 변환 창 / 이 파일 변환 / 잘못된 확장자 바로잡기 |
| `D` / `Shift+D` | 두 쪽 보기 / 읽는 방향 전환 |
| `P` / `.` / `,` | 애니메이션 재생·일시정지 / 프레임 단위 이동 |
| `F11` / `Ctrl+M` / `F2` / `F1` | 전체 화면 / 메뉴 표시줄 / 설정 / 단축키 도움말 |
| `Tab` | 플로팅 도구 모음 보이기 / 숨기기 |
| `I` | 이미지 정보 창 (NovelAI·WebUI·ComfyUI 프롬프트와 설정, 스텔스 정보, EXIF·색 프로필·HDR, 원본 메타데이터) |

## 일괄 변환

`Ctrl+B`(또는 우클릭 메뉴 **일괄 변환…**)로 폴더나 압축파일의 이미지를 한꺼번에 변환합니다. 변환 결과 미리 보기, 형식별 세부 설정(AVIF · JPEG XL · PNG), 백그라운드 실행과 중단/이어하기를 지원합니다.

지금 보는 파일 하나만 바꾸려면 `Ctrl+Shift+B`(또는 우클릭 메뉴 **이 파일 변환…**)를 누릅니다. 같은 창이 그 파일 하나로 열려 형식·품질·무손실·긴 변·메타데이터·형식별 세부 설정과 미리 보기를 모두 쓸 수 있고, 결과는 원본 옆(압축파일 안의 페이지는 압축파일이 있는 폴더)에 저장됩니다. 디스크에 있는 파일을 변환하므로 저장하지 않은 편집은 들어가지 않습니다. 편집까지 담으려면 다른 이름으로 저장(`Ctrl+Shift+S`)을 씁니다.

명령줄 도구 `iv.exe`로도 동일한 변환을 실행할 수 있습니다:

```bash
iv formats                                                              # 등록된 디코더 목록
iv probe <파일|폴더>                                                     # 형식·크기·확장자 불일치 확인
iv convert --to webp --opt quality=82 --max 1920 --out out <파일|폴더>   # 일괄 변환
iv convert --to jxl --out out <JPEG 파일|폴더>                           # JPEG 무손실 JXL 재압축
iv fix-ext --dry-run <파일|폴더>                                         # 잘못된 확장자 찾기
```

형식별 세부 옵션과 JPEG XL 무손실 재압축 동작은 [상세 가이드](docs/GUIDE.md#일괄-변환-세부-옵션)를 참고하세요.

## 설정 및 Windows 통합

- **설정**: `F2` 또는 `%APPDATA%\image-viewer\settings.toml` (일반 · 보기 · 탐색 · 저장 4개 탭, 한국어/English 즉시 전환)
- **단축키 변경**: `%APPDATA%\image-viewer\keymap.toml`
- **기본 뷰어 · 탐색기 썸네일**: 설정(`F2`) > 일반에서 연결 프로그램 및 탐색기 썸네일(`image_viewer_thumbs.dll`)을 관리자 권한 없이 등록·해제할 수 있습니다.

전체 설정 키 목록과 동작 세부 사항은 [상세 가이드](docs/GUIDE.md#설정-settingstoml)를 참고하세요.

## 소스에서 빌드

필요 도구: Rust 1.98+ (MSVC), Visual Studio 2022 Build Tools (C++ 워크로드), [NASM](https://www.nasm.us/) (`winget install NASM.NASM`).

```bash
cargo test --workspace --locked
cargo build --release --workspace
```

## 문서

- [상세 가이드 (docs/GUIDE.md)](docs/GUIDE.md) — 전체 단축키, `settings.toml` 키, CLI 옵션, JPEG XL 세부 동작, 릴리스 절차
- [로드맵 (docs/ROADMAP.md)](docs/ROADMAP.md) — 단계별 개선 계획
- [변경 기록 (CHANGELOG.md)](CHANGELOG.md) — 버전별 변경 사항
- [아키텍처 (docs/ARCHITECTURE.md)](docs/ARCHITECTURE.md) — 구조와 설계
- [디자인 기준 (DESIGN.md)](DESIGN.md) — 색 토큰, 유리 HUD, 컴포넌트 상태, 시안과 구현의 차이
- [개발 규칙 (AGENTS.md)](AGENTS.md) — 빌드·테스트·캐시 관리 규칙

## 라이선스

[MIT](LICENSE). 배포 zip에 포함된 `THIRD-PARTY-NOTICES.txt`와 `RUST-STD-COPYRIGHT.html`에서 오픈 소스 고지를 확인할 수 있습니다.
