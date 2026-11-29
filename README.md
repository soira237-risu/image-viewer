# image-viewer

Rust로 만드는 작고 빠른 Windows 이미지 뷰어. GPU 드라이버도 UI 툴킷도 쓰지 않는 순수 Win32 창: 사진 한 장 띄운 상태 메모리 약 43 MB, 실행 후 50 ms 안에 사진 표시.

- **속도 우선**: 저해상도 미리보기 먼저 표시, 나선형 미리 읽기, GC 없는 일정한 반응성
- **다양한 형식**: JPEG, PNG, WebP, GIF, TIFF, AVIF, HEIC, JPEG XL, RAW, SVG 등
- **간단한 편집**: 회전, 뒤집기, 자르기, 크기 변경, 기본 보정, 실행 취소/다시 실행
- **형식 변환**: 다른 이름으로 저장, 잘못된 확장자 바로잡기(Ctrl+E), 일괄 변환(명령줄 `iv convert`)

## 상태

M0~M6 완료:

- 빠른 보기: CPU 렌더러(보이는 부분만 SIMD 리샘플, 크게 줄일 때는 절반·4분의 1 크기 단계에서, GDI로 표시), 100%는 화면 픽셀에 맞춰 원본 그대로(번짐 없음), 미리보기 먼저, 방향 고려 미리 읽기(메모리 예산에 들어가는 이웃만), 키를 누르고 있을 때의 빠른 넘김
- 16비트·부동소수 이미지는 화면용 8비트로 바꿔 캐시(디코드 작업자에서, 메모리 절반 이하). 저장은 파일을 다시 읽어 원래 정밀도로
- 형식: JPEG, PNG/APNG, GIF, WebP, AVIF, HEIC, JPEG XL, TIFF, BMP, ICO, QOI, TGA, PNM, DDS, EXR, HDR, SVG, 카메라 RAW, ICC 색 관리 (HEIC와 RAW는 Windows 코덱으로 읽음: [선택 코덱](#선택-코덱-heicraw) 참고). 사진의 방향은 JPEG의 EXIF뿐 아니라 AVIF 컨테이너의 회전·뒤집기(`irot`/`imir`, 휴대폰이 씀)도 따르고, AVIF에 든 ICC 프로필도 적용. 저장·변환한 파일은 보이던 방향 그대로 픽셀에 담김. 메타데이터를 유지한 채 프로필을 담지 못하는 형식(AVIF·BMP·QOI·GIF)으로 저장하면 픽셀을 sRGB로 바꿔 보이던 색 그대로 (`--no-metadata`면 프로필만 빠지고 픽셀은 바꾸지 않으므로, P3 같은 넓은 색역 사진은 색이 달라 보일 수 있음)
- 압축파일: ZIP/CBZ, 7z/CB7 (만화 두 쪽 보기, 7z는 페이지가 든 압축 블록만 풂). `\`로 구분한 항목 이름(일부 Windows 도구)도 열림. 압축파일 밖을 가리키는 이름(`..`, `C:`, `/`로 시작)의 항목은 목록에서 빠짐. 항목 하나는 1 GiB까지 읽음. 7z의 헤더(파일 목록)는 풀어서 17 MiB까지(헤더 압축 사전 16 MiB까지, py7zr 기본값 포함), 압축 사전은 1 GiB까지만 받음
- SVG: 문서 안에 `data:`로 넣은 이미지만 그림. 바깥 파일·네트워크 경로(`\\서버\...`)를 가리키는 이미지는 읽지 않고 빈 칸으로 둠
- 편집: 회전·뒤집기·자르기·보정·크기 변경, 실행 취소, 저장/다른 이름으로 저장 (JPEG 회전은 무손실, JPEG XL은 제자리 저장 때 무손실)
- 변환: 9개 형식 인코더, 확장자 바로잡기(뷰어 Ctrl+E, `iv fix-ext`), 일괄 변환(`iv convert`, 명령줄 전용)
- JPEG XL 쓰기: 참조 구현 libjxl 0.12 (정적 링크). 손실(품질 1–100)·무손실, 알파·16비트 유지, ICC·EXIF 기록. 편집하지 않은(회전·뒤집기만 한) JPEG은 화질 손실 없이 JPEG XL로 다시 담아 줄이고(JPEG 계수를 그대로 보관), 그 JPEG XL을 다시 JPEG으로 바꾸면 원본 JPEG이 바이트 단위로 그대로 돌아옴. 자세한 것은 [JPEG XL 저장](#jpeg-xl-저장)

설계와 개발 단계는 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), 개발 규칙(빌드 캐시 용량 관리 포함)은 [AGENTS.md](AGENTS.md), 버전별 변경은 [CHANGELOG.md](CHANGELOG.md) 참고.

## 설치

GitHub 릴리스에서 `image-viewer-<버전>-x86_64-windows.zip`을 받아 원하는 폴더에 풀고 `image-viewer.exe`를 실행. 설치 과정·관리자 권한·Visual C++ 재배포 패키지가 필요 없음 (C 런타임이 실행 파일 안에 들어 있음).

### 설치 스크립트 (시작 메뉴·설치된 앱·기본 앱까지)

[`scripts/install.ps1`](scripts/install.ps1)(0.2.0 다음 릴리스부터는 zip 안에도 있음)은 현재 사용자에게, 관리자 권한 없이 설치함. Windows PowerShell 5.1에서도 돌아감.

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1                  # 푼 zip 폴더 안에서: 그 파일들을, 그 밖에서: GitHub의 최신 릴리스를
powershell -ExecutionPolicy Bypass -File install.ps1 -Version v0.2.0  # 특정 릴리스
powershell -ExecutionPolicy Bypass -File install.ps1 -Zip <받은 zip>  # 받아 둔 zip (옆에 .sha256이 있으면 확인)
```

- 하는 일: 릴리스 zip을 받아 `.sha256`으로 확인 → `%LOCALAPPDATA%\Programs\image-viewer`에 복사(`-Dir`로 바꿀 수 있음) → "연결 프로그램"·기본 앱 등록(`--register`)과 [탐색기 썸네일](#탐색기-썸네일) 등록(`-NoThumbnails`면 안 함) → 시작 메뉴 바로 가기, 설정 > 앱 > 설치된 앱 항목 → 기본 앱 화면 열기
- 기본 이미지 프로그램은 Windows가 사용자만 고르게 하므로, 열린 기본 앱 화면(image-viewer)의 **기본값 설정**을 누름
- 업그레이드: 같은 명령을 다시 실행 (설정은 그대로). `-Dir`를 주지 않으면 앞서 설치한 폴더(설치된 앱 항목에 적힌 곳)에 다시 설치함. 뷰어가 실행 중이면 멈추고 닫으라고 알림. 모든 파일을 먼저 옆에 복사한 뒤 바꾸므로, 중간에 실패하면(디스크 가득 참 등) 이전 설치가 그대로 남음. 탐색기가 썸네일 DLL을 쥐고 있으면 옛 파일을 옆으로 옮기고 바꿈(다음 설치·제거 때 지움). 새 릴리스에 없는 이전 파일은 지움
- 제거: 설정 > 앱 > 설치된 앱의 image-viewer **제거**, 또는 `install.ps1 -Uninstall` — 등록 해제, 바로 가기·설치된 앱 항목 삭제, 설치가 넣은 파일(`install-files.txt`에 적힌 것)만 지우고 폴더는 비었을 때만 지움. 등록이 다른 폴더의 뷰어를 가리키면 그 등록은 건드리지 않음. 설정·기록은 남김(`-RemoveSettings`면 함께 지움). 드라이브 루트(`C:\`)에는 설치·제거하지 않음

- 요구 사항: Windows 10 1703 이상 또는 Windows 11, 64비트(x64)
- zip 내용: `image-viewer.exe`(뷰어), `iv.exe`(명령줄 도구: 일괄 변환·확장자 바로잡기·정보·속도 측정), `image_viewer_thumbs.dll`([탐색기 썸네일](#탐색기-썸네일), 등록했을 때만 탐색기가 씀), `README.md`, `CHANGELOG.md`, `LICENSE`, `THIRD-PARTY-NOTICES.txt`·`RUST-STD-COPYRIGHT.html`(실행 파일에 들어 있는 오픈 소스 패키지의 라이선스)
- 받은 파일 확인: 같은 이름의 `.sha256` 파일에 든 값과 `Get-FileHash <zip 파일>`의 값이 같아야 함
- `…-symbols.zip`은 비정상 종료 기록(`crash.log`)을 분석할 때 쓰는 디버그 기호(.pdb). 뷰어를 쓰는 데는 필요 없음. 배포한 실행 파일에는 .pdb가 없어 `crash.log`의 뷰어 프레임은 이름 대신 `[image-viewer.exe+0x…]`(실행 파일 시작 주소로부터의 오프셋)로 남고, 보고서 머리의 `image:` 줄에 시작 주소·링크 시각·.pdb의 GUID가 있음. 같은 릴리스의 `image-viewer.exe`와 풀어 둔 기호 폴더로 `pwsh -File scripts/symbolize.ps1 -CrashLog <crash.log> -Exe <image-viewer.exe> -Symbols <기호 폴더>`를 실행하면 Windows의 `dbghelp.dll`로 각 프레임에 함수 이름과 파일:줄을 붙여 보여 줌 (디버거 설치 불필요, 다른 빌드의 crash.log면 경고). `symbolize.ps1`은 배포 zip이 아니라 저장소에 있고, 프레임을 실행 파일 이름으로 찾으므로 `-Exe`에는 crash.log에 적힌 것과 같은 이름의 파일을 줄 것(이름을 바꿔 쓴 경우 그 이름으로 복사)
- 기본 뷰어로 쓰려면 [기본 뷰어로 쓰기](#기본-뷰어로-쓰기) 참고. 지울 때는 등록을 해제(`image-viewer --unregister`, 탐색기 썸네일을 등록했으면 `image-viewer --unregister-thumbnails`도)한 뒤 폴더를 지우고, 설정(`%APPDATA%\image-viewer`)과 기록(`%LOCALAPPDATA%\image-viewer`)도 필요 없으면 지움

### 선택 코덱 (HEIC·RAW)

HEIC/HEIF와 카메라 RAW는 뷰어 안에 디코더가 없고 Windows 이미지 코덱(WIC)으로 읽음. Microsoft Store에서 아래 확장을 설치해야 열림. 없으면 열 때 제목 표시줄에 어떤 확장이 필요한지 표시됨.

| 형식 | 필요한 확장 (Microsoft Store) |
|---|---|
| HEIC/HEIF (아이폰 사진 등) | **HEIF 이미지 확장** + **HEVC 비디오 확장** (HEVC는 PC에 따라 유료) |
| 카메라 RAW (CR2·CR3·NEF·ARW·RAF·ORF·RW2·DNG 등) | **Raw 이미지 확장** |

AVIF·WebP·JPEG XL을 비롯한 나머지 형식은 모두 뷰어 안의 디코더로 읽으므로 따로 설치할 것이 없음. RAW는 아직 실제 카메라 파일로 검증하지 못함.

## 업그레이드

설치 과정이 없는 휴대용 zip이므로 업그레이드도 파일을 바꾸는 것이 전부.

1. 새 버전 받기: [릴리스 페이지](https://github.com/soira237-risu/image-viewer/releases)에서 새 zip을 받음. 새 버전이 있는지는 설정(F2) > 일반의 **업데이트 확인** 버튼으로 알 수 있고, 새 버전이 있으면 **릴리스 페이지 열기**가 그 버전의 페이지를 엶 (명령줄: `image-viewer --check-update`, 결과를 출력하고 끝남, 확인하지 못하면 종료 코드 1)
2. 뷰어를 모두 닫음 (실행 중인 exe는 덮어쓸 수 없음)
3. 둘 중 하나:
   - 쓰던 폴더에 `image-viewer.exe`, `iv.exe`, `image_viewer_thumbs.dll`을 **모두** 덮어씀 (나머지 파일도 새 zip의 것으로 바꾸면 됨). 탐색기 썸네일을 등록해 두었으면 탐색기가 DLL을 쥐고 있어 덮어쓰지 못할 수 있음: 썸네일을 띄우는 `dllhost.exe`(COM Surrogate)가 끝나기를 잠시 기다리거나 로그아웃 후 다시 시도
   - 또는 다른 폴더에 새로 풂

설정·단축키(`%APPDATA%\image-viewer`의 `settings.toml`·`keymap.toml`·`window.toml`)는 실행 파일 밖에 있으므로 어느 쪽이든 그대로 남음.

"연결 프로그램" 등록(아래 [기본 뷰어로 쓰기](#기본-뷰어로-쓰기))은 실행 파일의 경로를 기억함. 같은 폴더에 덮어썼으면 그대로 맞음. 다른 폴더에 풀었을 때:

- 예전 폴더를 지운 뒤 새 뷰어를 한 번 실행하면, 등록이 가리키던 exe가 없으므로 뷰어가 시작할 때 등록을 새 exe로 고침 (제목 표시줄에 알림, 시작을 늦추지 않도록 별도 스레드에서)
- 예전 폴더가 아직 있으면 아무것도 바꾸지 않음 (일부러 두 벌을 쓰는 경우를 위해). 설정 > 일반에 "다른 사본에 등록됨: <경로>"로 나오므로, 새 뷰어로 옮기려면 거기서 **등록**을 누름
- 예전 exe가 있는지 알 수 없을 때도 바꾸지 않음: 빼 둔 USB·외장 드라이브, 연결되지 않은 네트워크 공유, 읽을 권한이 없는 폴더. 저절로 고치는 것은 그 드라이브(공유)는 읽히는데 파일이 없을 때뿐
- `--settings <파일>`로 따로 설정 파일을 준 실행(시험용, 두 번째 사본)은 시작할 때 등록을 고치지 않음. 필요하면 그 창의 **등록**을 누름
- [탐색기 썸네일](#탐색기-썸네일) 등록도 같은 규칙: 등록이 가리키는 DLL이 없어졌고 새 exe 옆에 DLL이 있으면 시작할 때 새 DLL로 고침 (썸네일을 그리는 확장자 목록은 그대로)

업데이트 확인은 버튼을 누르거나 `--check-update`를 줄 때만 GitHub(`api.github.com`)에 한 번 물어봄: 자동·주기 확인은 없고, 보내는 것은 User-Agent의 버전(`image-viewer/<버전>`)뿐 (쿠키·Windows 자격 증명·사용 기록 없음). Windows의 WinHTTP를 쓰므로 시스템 프록시 설정을 따르고, 답이 없으면 10초쯤(WinHTTP의 시간 단위 때문에 실제로는 12초 안팎) 뒤 포기함. 결과는 설정 창의 상태 줄에: 최신 버전 / 새 버전(번호) / 확인하지 못함(인터넷 연결 없음, 응답 시간 초과, 보안 연결 실패, 요청 한도 초과 — GitHub은 로그인하지 않은 요청을 주소당 시간당 60번으로 제한, 그 밖의 HTTP 상태, 알아볼 수 없는 응답). 확인하는 동안에도 뷰어는 그대로 쓸 수 있고, 설정 창이나 뷰어를 닫아도 됨

## 소스에서 빌드

필요: Rust 1.98 이상 (MSVC 툴체인), Visual Studio 2022 Build Tools (C++ 워크로드), NASM (AV1 디코더 `rav1d`의 어셈블리 최적화용), CMake (JPEG XL 인코더 libjxl 빌드용: Build Tools의 C++ 워크로드에 들어 있는 것을 빌드가 스스로 찾으므로 PATH에 넣지 않아도 됨, 처음 한 번 1–2분).
C 런타임 정적 링크 등 모든 빌드에 공통인 설정은 `.cargo/config.toml`에 있음 (`RUSTFLAGS` 환경 변수를 쓰면 이 설정이 무시됨).

```bash
winget install NASM.NASM   # PATH에 없으면 환경 변수 NASM에 nasm.exe 경로 지정
```

```bash
cargo test
cargo build --release
./target/release/iv formats            # 형식별 등록 디코더
./target/release/iv probe <파일|폴더>   # 형식·크기·방향, 확장자 불일치 표시
./target/release/iv bench <파일|폴더>   # probe / preview / decode 시간 측정
./target/release/iv convert --to webp --opt quality=82 --max 1920 --out out <파일|폴더>   # 일괄 변환
./target/release/iv convert --to jpg --no-metadata --out out <파일|폴더>   # 위치(EXIF)·XMP·ICC·주석을 지운 사본 (JPEG→JPEG은 다시 압축하지 않음)
./target/release/iv convert --to jxl --out out <JPEG 파일|폴더>   # JPEG을 손실 없이 JPEG XL로 다시 담기 (보통 20–30% 작아짐)
./target/release/iv convert --to jpg --out back <JPEG XL 파일>   # 그렇게 만든 JPEG XL에서 원본 JPEG을 그대로 되살리기
./target/release/iv convert --to jxl --opt quality=80 --opt effort=7 <PNG 등>   # 손실 JPEG XL (기본 quality=90, effort=7)
./target/release/iv convert --to jxl --opt lossless=true <PNG 등>   # 무손실 JPEG XL
./target/release/iv convert --to jxl --opt lossless_jpeg=false --opt quality=75 <JPEG>   # JPEG도 픽셀로 다시 인코딩
./target/release/iv fix-ext --dry-run <파일|폴더>   # 내용과 다른 확장자 찾기 (빼면 실제로 바꿈)
./target/release/image-viewer <파일|폴더>    # 뷰어 (--trace: 시작 단계별 시간 출력, --no-activate: 포커스를 가져가지 않고 열기, 최대화·전체 화면 시작 설정도 따르지 않음)
./target/release/image-viewer --version     # 버전 (`iv --version`도 같음)
./target/release/image-viewer --check-update   # GitHub에 최신 릴리스를 물어 결과를 출력 (창 없음, 확인하지 못하면 종료 코드 1)
./target/release/image-viewer --register    # "연결 프로그램"·기본 앱 목록에 등록 (이 사용자만, --unregister로 해제)
./target/release/image-viewer --register-thumbnails   # 탐색기 썸네일 등록 (같은 폴더의 image_viewer_thumbs.dll, --unregister-thumbnails로 해제)
```

### 릴리스 만들기

1. `Cargo.toml`의 `version`을 올리고 `CHANGELOG.md`에 `## [버전]` 절을 씀 (그 절이 릴리스 설명이 됨)
2. `v<버전>` 태그를 push → [`.github/workflows/release.yml`](.github/workflows/release.yml)이 테스트, 패키지, GitHub 릴리스(zip·`.sha256`·symbols zip)까지 진행. 수동 실행(workflow_dispatch)은 태그를 골라 실행해도 릴리스를 만들지 않고(태그·버전 일치만 확인) 결과물만 작업 아티팩트로 남김. 게시는 태그 push 이벤트에서만

같은 과정을 로컬에서: `pwsh -File scripts/package.ps1 -Jobs 3` → `target/dist/`. [scripts/package.ps1](scripts/package.ps1)이 순서대로 확인하고 하나라도 어긋나면 멈춤:

- 저장소 최상위에 `LICENSE` 파일이 있는지 (MIT. zip에 그대로 들어감)
- 태그와 `Cargo.toml` 버전이 같은지, `CHANGELOG.md`에 그 버전 절이 있는지, `rust-version`이 잠긴 의존성들의 최소 Rust 버전 이상인지
- 깨끗한 릴리스 빌드(`target/package-build`, 성공·실패·Ctrl+C 어느 쪽으로 끝나도 지움. `-KeepBuild`면 남김): 빌드한 컴퓨터의 경로(사용자 폴더·Cargo 폴더·저장소 위치)를 `--remap-path-prefix`로 지움 (.pdb는 rustc가 원래 파일 이름만 넣음)
- 두 실행 파일이 C 런타임 DLL(`VCRUNTIME140.dll` 등)을 가져다 쓰지 않는지, 빌드 경로가 들어 있지 않은지, 버전이 맞는지
- 서드파티 고지: [scripts/notices.ps1](scripts/notices.ps1)이 `Cargo.lock`과 로컬 Cargo 레지스트리에서 실행 파일에 들어가는 패키지(빌드 스크립트·프로시저 매크로·테스트 전용 제외)의 라이선스와 전문을 모아 `THIRD-PARTY-NOTICES.txt`를 씀. 허용 목록 밖의 라이선스나 전문이 없는 패키지가 있으면 실패

### 기본 단축키

| 키 | 동작 |
|---|---|
| Ctrl+O | 파일 열기 |
| 파일·폴더 끌어다 놓기 | 열기 (폴더·압축파일은 첫 이미지부터) |
| →, Space, PageDown / ←, Backspace, PageUp | 다음 / 이전 (누르고 있으면 빠른 넘김; 폴더 끝에서는 설정 "폴더 끝에서"에 따라 처음으로·멈춤·다음 폴더로) |
| 마우스 앞으로 / 뒤로 버튼 | 다음 / 이전 |
| Home / End | 처음 / 마지막 |
| R, Ctrl+R / L, Ctrl+L | 시계 / 반시계 방향 회전 |
| H / V | 좌우 / 상하 뒤집기 |
| Shift+드래그, C 또는 Enter | 영역 선택, 선택 영역으로 자르기 |
| Ctrl+Z / Ctrl+Y | 실행 취소 / 다시 실행 |
| Ctrl+S / Ctrl+Shift+S | 저장 / 다른 이름으로 저장 |
| Ctrl+E | 확장자 바로잡기 (내용은 WebP인데 이름이 `.jpg`이면 `.webp`로 이름만 바꿈, 같은 이름의 파일은 덮어쓰지 않음). 파일 복사·경로 복사와 마찬가지로 화면에 보이는 이미지에만 |
| Delete | 휴지통으로 옮기기 (먼저 물음, 설정에서 끌 수 있음; 저장하지 않은 편집이 있으면 항상 물음). 화면에 보이는 이미지만 옮기고, 누르고 있어도 한 장만. 다음 이미지로 넘어감 (마지막이었으면 이전 이미지) |
| Ctrl+C | 이미지 복사 (보이는 그대로: 편집 적용, 투명도 유지) |
| Ctrl+Alt+C | 파일 복사 (탐색기에 붙여 넣으면 파일이 복사됨) |
| Ctrl+Shift+C | 경로 복사 (텍스트) |
| Ctrl+Shift+E | 폴더에서 보기 (탐색기에서 파일 선택) |
| F, Ctrl+0 | 창에 맞춤 |
| 1, Ctrl+1 | 100% |
| ↑ / ↓ | 창보다 긴 이미지를 위·아래로 스크롤 (창 높이의 8분의 1씩, 폭에 맞춤이나 확대한 상태에서) |
| +, =, Ctrl++ / -, Ctrl+- | 확대 / 축소 |
| 휠 | 커서 기준 확대·축소 (설정에서 "휠로 사진 넘기기"를 켜면 이전·다음, 확대·축소는 Ctrl+휠). 폭에 맞춘 이미지가 창보다 길면 휠은 스크롤하고, "휠로 사진 넘기기"가 켜져 있으면 끝에 닿은 뒤 다음 휠로 넘어감 |
| 드래그 | 이동 |
| 더블클릭 | 맞춤 ↔ 100% |
| F11, Alt+Enter | 전체 화면 |
| D / Shift+D | 두 쪽 보기 / 읽는 방향 전환 |
| E | 편집 패널 (보정 슬라이더, 크기 변경, 저장 품질) |
| P | 움직이는 이미지(GIF·WebP·APNG·JPEG XL) 재생 / 일시정지 |
| . / , | 다음 / 이전 프레임 (일시정지하고 한 프레임씩, 끝에서는 반대쪽 끝으로. 누르고 있으면 계속 넘어감) |
| Ctrl+M | 메뉴 표시줄 보이기 / 숨기기 (처음에는 숨김. 보일 때는 Alt나 F10, Alt+글자로도 메뉴를 엶. 전체 화면에 들어가면 숨겼다가 나오면 되돌림) |
| 우클릭 | 모든 명령 메뉴 (단축키 표시, 메뉴 표시줄 켜고 끄기 포함) |
| F2 | 설정 |
| F1 | 단축키 도움말 (지금 키맵 그대로의 키·마우스 목록) |
| Shift+F1 | 정보 (버전, 설정·기록 폴더) |
| Esc | 선택 해제 → 전체 화면 해제 → 종료 |
| Ctrl+W, Ctrl+Q | 종료 |

한글 입력 상태(IME 한글 모드)여도 R·F·D 같은 한 글자 단축키가 그대로 동작함 (뷰어 창에서는 입력기를 끔).

저장(Ctrl+S)은 파일 내용의 실제 형식으로 씀: 이름이 `.jpg`인 WebP는 WebP 그대로(투명도·무손실 유지). 제목 표시줄에 "확장자가 내용과 다름"이 보이면 Ctrl+E로 이름을 바로잡을 수 있음. 움직이는 이미지(GIF·WebP·APNG·JPEG XL, 첫 프레임만 저장되므로 원본 보호), 압축파일 안의 페이지, 쓸 수 없는 형식(HEIC·RAW 등)은 그 자리에 저장하지 않고 이유를 보여 준 뒤 다른 이름으로 저장을 엶. 너무 커서 첫 프레임만 보여 주는 애니메이션도 마찬가지. GIF와 움직이는 WebP·PNG는 다 읽기 전에는 몇 프레임인지 알 수 없으므로 저장하지 않고 다 읽은 뒤 다시 저장하라고 알려 줌 (저장 확인에서 "예"를 골라도 다음·이전·열기·종료는 진행하지 않음). 저장하는 동안에는 편집·실행 취소·두 번째 저장·이름 바꾸기를 받지 않고, 다음·이전·열기·종료는 저장이 끝난 뒤 이어서 진행함 (저장이 실패하면 진행하지 않고 편집은 남음).

설정은 F2 또는 `%APPDATA%\image-viewer\settings.toml` (`--settings <파일>`로 다른 파일 지정).
설정 창은 탭 네 개로 나뉨 (Ctrl+Tab / Ctrl+Shift+Tab 또는 Ctrl+PageDown / PageUp으로 탭 이동, Tab은 보이는 탭의 컨트롤 사이만). 뷰어처럼 어두운 화면(Windows 고대비 모드에서는 사용자가 고른 색). 바꾼 값은 바로 화면에 미리 적용되고:

- **저장**(또는 Enter): 파일에 쓰고 창을 닫음. 쓰지 못하면 이유를 알리고 창은 열어 둠
- **취소**(또는 Esc, 창의 X, F2를 다시 누름): 창을 열 때의 값으로 되돌리고 닫음 (편집 패널에서 바꾼 저장 품질은 그대로)
- **기본값**: 모든 탭의 값을 기본으로 바꿈 (저장을 눌러야 남음)
- "연결 프로그램"·탐색기 썸네일 등록과 업데이트 확인은 누르는 즉시 일어나며 저장·취소와 상관없음

| 탭 | 항목 | `settings.toml` 키와 값 (기본값 먼저) |
|---|---|---|
| 일반 | 언어 | `language = "ko"` / `"en"` |
| 일반 | 시작할 때 창: 지난번 그대로 / 최대화 / 전체 화면 | `startup_window = "remember"` / `"maximized"` / `"fullscreen"` (시작할 때 한 번만. 최대화·전체 화면을 풀면 지난번 창 크기·위치로) |
| 일반 | 휠로 사진 넘기기 | `wheel_navigates = false` |
| 일반 | 휴지통으로 옮기기 전에 묻기 | `confirm_delete = true` |
| 일반 | "연결 프로그램" 등록·해제·기본 앱 (파일에 남지 않고 바로 실행), 버전 | |
| 보기 | 열 때 크기: 창에 맞춤(확대 안 함) / 창에 맞춤(작은 것도 확대) / 폭에 맞춤(웹툰) / 원래 크기 | `zoom_on_open = "fit"` / `"fit_enlarge"` / `"fit_width"` / `"actual_size"` |
| 보기 | 배경색 | `background = [26, 26, 28]` |
| 보기 | 픽셀을 선명하게 보일 배율 | `nearest_above_zoom = 3.0` (1–64) |
| 보기 | 두 쪽 보기를 오른쪽에서 왼쪽으로 | `spread_right_to_left = true` |
| 보기 | 움직이는 이미지의 프레임 번호를 왼쪽 아래에 표시 ("프레임 3 / 20", 멈춰 있으면 "· 일시정지") | `frame_counter = true` |
| 탐색 | 정렬 기준: 이름 / 수정한 날짜 / 파일 크기, 거꾸로 | `sort = "name"` / `"modified"` / `"size"`, `sort_descending = false` |
| 탐색 | 폴더 끝에서: 처음으로 돌아가기 / 멈추기 / 다음 폴더로 넘어가기 | `at_end = "wrap"` / `"stop"` / `"next_folder"` |
| 탐색 | 미리 읽을 장수, 캐시 메모리(MiB, 다시 시작한 뒤 적용) | `prefetch_count = 6` (0–32), `cache_mib = 1024` (64–65536) |
| 저장 | 저장 품질 (JPEG·WebP·AVIF·JPEG XL) | `save_quality = 90` (1–100) |

- 열 때 크기는 새 이미지를 보일 때마다(열기·넘기기, 두 쪽 보기 포함) 적용. 맞춤 방식은 창 크기를 바꿔도 계속 맞춤(폭에 맞춤은 창 맨 위에 있던 줄을 그대로 둠). F(창에 맞춤)는 설정한 맞춤 방식으로 맞추고, "원래 크기"로 설정했으면 창 안에 들어오게 줄임. 폭에 맞춤은 창보다 긴 이미지를 맨 위부터 보여 주고 휠·↑↓·드래그로 스크롤 (Ctrl+휠은 확대·축소)
- 정렬: 날짜·크기가 같은 파일끼리는 이름의 자연 순서(A→Z). 바꾸면 열린 폴더를 바로 다시 정렬하고 보던 이미지는 그대로. 미리 읽기·두 쪽 보기·처음/마지막도 이 순서를 따름. 압축파일 안의 페이지는 항상 이름 순서
- 다음 폴더로 넘어가기: 마지막 이미지에서 다음으로 가면 같은 상위 폴더에 있는 다음 폴더(이름의 자연 순서, 이미지가 없는 폴더와 숨김·시스템 폴더는 건너뜀)의 첫 이미지로, 첫 이미지에서 이전으로 가면 이전 폴더의 마지막 이미지로 감. 압축파일을 보고 있으면 같은 폴더의 다음·이전 압축파일(이미지가 없거나 읽을 수 없는 것은 건너뜀). 넘어갈 때마다 제목 표시줄에 새 폴더·압축파일 이름이 나오고, 더 갈 곳이 없으면 그 자리에서 "다음 폴더가 없습니다"라고 알림. 키를 누르고 있는 동안(자동 반복)에는 끝에서 멈추고, 다시 눌러야 넘어감. 찾기는 별도 스레드에서 함 (폴더가 많거나 7z가 커도 창이 멈추지 않음)
- 예전 설정 파일의 `wrap = true` / `false`는 `at_end = "wrap"` / `"stop"`으로 읽고, 설정 창에서 저장하면 `at_end`만 씀. 알 수 없는 값(`zoom_on_open = "fill"` 등)은 파일 전체를 버리지 않고 그 항목만 기본값으로 씀

설정 파일이나 키맵 파일을 읽지 못하면 시작할 때 제목 표시줄에 이유(파일·줄 번호)가 첫 명령 전까지 표시됨. 읽지 못한 설정 파일은 설정 창에서 저장할 때 `settings.toml.bak`(있으면 `.bak2`, …)으로 보관한 뒤 새로 씀. 설정 파일은 임시 파일에 쓴 뒤 바꿔치기하므로 저장 도중 꺼져도 망가지지 않음.
창 위치·크기·최대화 상태는 닫을 때 설정 파일 옆의 `window.toml`에 따로 기록되어 다음 실행 때 그대로 열림 (`settings.toml`은 설정 창에서 저장할 때만 쓰므로 직접 고친 값·주석은 그대로 남음) (전체 화면은 기억하지 않음, 연결이 끊긴 모니터 위치는 무시). 처음 열 때는 주 모니터 배율에 맞춘 1280×800(논리 픽셀) 크기로 가운데에 열림.
오류 기록: 콘솔 없이 실행되므로 열기·저장·폴더 읽기 실패 같은 진단 내용은 `%LOCALAPPDATA%\image-viewer\image-viewer.log`에도 남음 (무언가 기록할 때만 생김, 256 KiB를 넘으면 다음 실행에서 비우고 새로 씀, 한 번 실행에 128 KiB까지). 뷰어가 비정상 종료하면 `crash.log`(같은 폴더, 마지막 한 건만 보관)에 위치·백트레이스(프레임 주소와 실행 파일 기준 오프셋, 실행 파일의 시작 주소·.pdb 식별자)를 쓰고 그 경로를 알리는 창을 띄움. 기록을 쓰지 못하면(폴더 없음·디스크 가득 참·권한 없음) 창은 파일을 남겼다고 하지 않고 그 이유와 패닉 메시지·위치를 보여 줌. 손상된 파일 때문에 디코더가 패닉해도 그 이미지만 "열 수 없습니다"로 실패하고 뷰어는 계속 동작함.

### JPEG XL 저장

JPEG XL 인코더는 참조 구현 libjxl 0.12를 실행 파일에 정적으로 넣은 것 (읽기는 그대로 jxl-oxide). 옵션 (`iv convert --opt`):

| 옵션 | 범위 | 기본 | 뜻 |
|---|---|---|---|
| `quality` | 1–100 | 90 | libjxl `JxlEncoderDistanceFromQuality`와 같은 대응으로 거리(distance)로 바꿈: 90 → 1.0("눈으로 보기에 무손실"), 75 → 2.35, 50 → 4.6. 100은 무손실 |
| `lossless` | true/false | false | 픽셀 그대로 무손실 |
| `effort` | 1–9 | 7 | 1은 빠르고 9는 느리지만 작음 (libjxl 기본 7) |
| `lossless_jpeg` | true/false | true | JPEG 원본을 손실 없이 다시 담기 (아래) |

기본값은 libjxl의 `cjxl`과 같음: **JPEG 원본**은 디코딩하지 않고 DCT 계수와 원본 복원 정보(`jbrd`)를 그대로 담음 (`quality`는 쓰이지 않음, 보통 원본보다 20–30% 작음). 회전·뒤집기만 했으면 JPEG XL의 방향 값으로 담아 역시 무손실. 자르기·크기 변경·보정이 있거나, libjxl이 받지 못하는 JPEG(산술 부호화, CMYK 등)이거나, EXIF에 바꿀 방향 태그가 없는 JPEG을 회전했으면 오류 없이 픽셀 인코딩으로 넘어감. **JPEG이 아닌 원본**은 quality 90(거리 1.0)의 손실 인코딩. 투명도와 16비트 깊이는 손실·무손실 모두 유지.

이렇게 만든 JPEG XL을 `--to jpg`로 바꾸면(편집이 없거나 회전·뒤집기만) 다시 인코딩하지 않고 원본 JPEG을 되살림: 편집이 없으면 원본과 바이트까지 같고, 회전·뒤집기는 EXIF 방향만 고침.

그렇게 만든 JPEG XL을 회전·뒤집기만 해서 다시 JPEG XL로 저장하면(`iv convert --to jxl --rotate cw`, 뷰어의 저장) 픽셀로 풀지 않고 안의 원본 JPEG을 되살려 방향만 고친 뒤 다시 담음: 크기가 그대로이고 원본 JPEG도 계속 되살릴 수 있음. 방향은 뷰어가 보여 주는 그대로 담음: libjxl은 첫 EXIF 세그먼트의 SHORT 형식 방향 태그만 읽으므로, 태그가 LONG 형식이거나 EXIF 세그먼트가 둘이라 다르게 읽으면 방향 태그를 고쳐서 다시 담고(되살린 JPEG도 그 태그만 다름), 그래도 다르면 픽셀 인코딩.

메타데이터는 다른 형식과 같은 규칙: ICC와 EXIF를 담고(EXIF는 JPEG XL 컨테이너의 `Exif` 상자), `--no-metadata`면 아무것도 담지 않음 (JPEG을 다시 담을 때는 위치·XMP·ICC·주석을 뺀 JPEG을 담음). 흑백 이미지에 흑백 ICC(감마 1.8 등)가 있으면 흑백 그대로 그 프로필과 함께 씀. JPEG XL 원본의 `Exif` 상자도 읽으므로 다른 형식으로 바꾸거나 다시 저장해도 EXIF가 따라감.

뷰어: 다른 이름으로 저장(`.jxl`)은 저장 품질 슬라이더를 `quality`로 쓰고, 편집하지 않은 JPEG은 위처럼 손실 없이 다시 담음. JPEG XL 파일을 그 자리에 저장(Ctrl+S, 또는 같은 파일로 다른 이름으로 저장)하면 항상 무손실로 씀 (원본이 무손실이거나 다시 담은 JPEG일 수 있으므로 저장할 때마다 화질이 떨어지지 않게 함). 부동소수점 이미지(HDR JPEG XL 등, 채널당 16비트 초과)는 그 정밀도로 쓰는 인코더가 없어 그 자리에 저장하지 않고 이유를 보여 준 뒤 다른 이름으로 저장을 엶.

### 기본 뷰어로 쓰기

설정(F2)의 "Windows '연결 프로그램' 목록"에서 **등록**을 누르면(또는 `image-viewer --register`) 지금 실행 중인 image-viewer.exe가 지원하는 모든 이미지·압축파일 확장자의 "연결 프로그램" 목록과 Windows 설정 > 기본 앱에 나타남. 현재 사용자(`HKEY_CURRENT_USER`)에만 쓰므로 관리자 권한이 필요 없음. Windows 10/11은 프로그램이 스스로 기본 앱이 되는 것을 막으므로, 기본 뷰어로 쓰려면 **기본 앱 설정…** 버튼으로 연 화면에서 image-viewer를 고름. **등록 해제**(`--unregister`)는 등록이 쓴 값만 지우고(다른 프로그램의 항목과 사용자가 고른 기본 앱 설정은 그대로) 원래대로 돌림. 버튼 아래 줄은 등록이 지금 어디를 가리키는지 보여 줌: "등록됨: 이 실행 파일" / "다른 사본에 등록됨: <경로>" / "없는 파일에 등록됨: <경로>" / "등록되지 않음". 실행 파일을 옮긴 경우는 [업그레이드](#업그레이드) 참고 (예전 exe가 없어졌으면 시작할 때 저절로 고쳐짐).

### 탐색기 썸네일

Windows 탐색기는 JPEG·PNG처럼 Windows가 아는 형식(과 Store 코덱 확장을 설치한 HEIC·RAW 등)만 썸네일을 그리고, 나머지는 아이콘으로 보여 줌. 설정(F2) > 일반의 "탐색기 썸네일"에서 **등록**을 누르면(또는 `image-viewer --register-thumbnails`) 뷰어 옆의 `image_viewer_thumbs.dll`이 그 나머지 형식의 썸네일을 그림: 예를 들어 TGA·PNM·EXR·HDR, 만화 압축파일(CBZ·CB7, 자연 순서로 첫 이미지가 표지), 그리고 이 PC에서 썸네일을 그리는 것이 없는 AVIF·JPEG XL·QOI·SVG 등.

- 이미 썸네일을 그리는 것이 있는 확장자는 건드리지 않음: Windows 자신(확장자, `SystemFileAssociations`, 인식 형식 `image`)과 다른 프로그램(PowerToys 등), 사용자가 고른 기본 프로그램의 것까지 확인함. 그래서 Windows가 그리는 JPEG·PNG는 그대로 Windows가 그림. 등록할 때마다 다시 고르므로, 나중에 코덱 확장을 설치한 형식은 다시 **등록**하면 Windows에 돌려줌
- 일반 `.zip`·`.7z`는 무엇이든 담는 파일이라 표지를 그리지 않음. HEIC·RAW는 뷰어도 Windows 코덱으로 읽으므로 대상이 아님 (코덱 확장을 설치하면 Windows가 썸네일을 그림)
- 현재 사용자(`HKEY_CURRENT_USER`)에만 쓰고 관리자 권한이 필요 없음. **등록 해제**(`--unregister-thumbnails`)는 뷰어가 쓴 값만 지움 (그 사이 다른 프로그램이 같은 확장자에 쓴 썸네일 처리기는 그대로)
- DLL은 탐색기 안이 아니라 Windows가 띄우는 별도 프로세스(`dllhost.exe`, COM Surrogate)에서 돌아감: 손상된 파일로 디코더가 실패해도 탐색기는 영향을 받지 않고 그 파일만 아이콘으로 남음
- EXIF 방향을 따르고, 투명한 부분은 투명하게 그림. 내장 미리보기가 썸네일 크기보다 크면(카메라 JPEG의 EXIF 썸네일·RAW 내장 JPEG 등) 그것을 써서 빠름
- 등록하기 전부터 아이콘으로 보이던 파일은 탐색기를 새로 고쳐야(F5) 바뀔 수 있음. 반대로 해제한 뒤에도 이미 그려진 썸네일은 Windows 썸네일 캐시에 남음: 지우려면 디스크 정리에서 "미리 보기 사진(Thumbnails)"을 정리
- 버튼 아래 줄은 등록이 가리키는 DLL을 보여 줌 ("연결 프로그램"과 같은 문구)

화면 언어는 한국어가 기본이고 설정(F2)의 "언어"에서 English로 바꿀 수 있음 (바로 적용, `settings.toml`의 `language = "ko"` / `"en"`).

단축키는 `%APPDATA%\image-viewer\keymap.toml`로 바꿀 수 있음 (`--keymap <파일>`로 다른 파일 지정):

```toml
[bindings]
"Q" = "app.quit"
"F" = ""          # 기본 바인딩 해제
"Ctrl+WheelDown" = "nav.next"   # 마우스: WheelUp, WheelDown, Mouse4(뒤로), Mouse5(앞으로)
```

키맵에서 휠에 명령을 묶으면 그 조합의 휠은 확대 대신 그 명령을 실행함 (한 칸에 한 번).

## 라이선스

[MIT](LICENSE). 실행 파일에 들어 있는 오픈 소스 패키지는 각자의 라이선스를 따르며, 배포 zip의 `THIRD-PARTY-NOTICES.txt`·`RUST-STD-COPYRIGHT.html`에 목록과 전문이 있음.
