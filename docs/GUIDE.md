# image-viewer 상세 가이드

이 문서는 [README.md](../README.md)에 다 담지 않은 설정 키, 전체 단축키, 일괄 변환 세부 옵션, JPEG XL 저장 동작, Windows 통합 및 릴리스 절차의 세부 내용을 정리한 문서입니다.

## 목차

- [지원 형식과 렌더링 세부](#지원-형식과-렌더링-세부)
- [전체 단축키와 키맵](#전체-단축키와-키맵)
- [이미지 정보 창 (`I`)](#이미지-정보-창-i)
- [설정 (`settings.toml`)](#설정-settingstoml)
- [일괄 변환 세부 옵션](#일괄-변환-세부-옵션)
- [JPEG XL 저장](#jpeg-xl-저장)
- [명령줄 도구 (`iv.exe` / `image-viewer.exe`)](#명령줄-도구-ivexe--image-viewerexe)
- [기본 뷰어 · 탐색기 썸네일 · 업그레이드 세부](#기본-뷰어--탐색기-썸네일--업그레이드-세부)
- [진단 로그 · 크래시 기호 분석](#진단-로그--크래시-기호-분석)
- [릴리스 만들기](#릴리스-만들기)

---

## 지원 형식과 렌더링 세부

- **렌더링**: CPU 렌더러가 화면에 보이는 영역만 SIMD로 리샘플링하고(크게 축소할 때는 1/2·1/4 밉맵 단계 사용), 100% 배율에서는 화면 픽셀에 맞춰 원본 그대로 표시합니다.
- **메모리 최적화**: 16비트·부동소수점 이미지는 디코드 작업자에서 화면용 8비트로 변환해 캐시하고, 저장 시에는 원본 파일을 다시 읽어 원래 정밀도를 유지합니다.
- **HDR(부동소수 EXR · Radiance HDR · float JPEG XL · 10/12비트 PQ·HLG AVIF · `cICP` PNG · Ultra HDR JPEG)**:
  - SDR 화면에서는 1.0 위 하이라이트를 자르지 않고, 이미지의 최대 밝기(상위 0.1% 제외)에 맞춰 부드럽게 톤매핑합니다(중간 밝기 아래는 유지, RGB 비율 보존). 8비트 저장·썸네일·클립보드에도 동일한 곡선을 씁니다.
  - Windows HDR 모드 모니터에서는 하이라이트가 있는 이미지를 보는 동안에만 `d3d11`·`dxgi`·`dcomp`를 지연 로딩해 Direct3D scRGB 스왑 체인으로 표시하고, 다른 이미지로 넘어가거나 SDR 모니터로 이동하면 해제해 GDI로 돌아갑니다. 설정(F2) > 보기(`hdr_output`)에서 끌 수 있습니다.
- **색 관리 및 방향**: JPEG EXIF뿐 아니라 AVIF 컨테이너의 회전·뒤집기(`irot`/`imir`)와 ICC 프로필도 적용합니다. 프로필을 담지 못하는 형식(AVIF·BMP·QOI·GIF)으로 저장할 때는 픽셀을 sRGB로 변환해 보이는 색을 유지합니다(`--no-metadata` 사용 시 픽셀은 바꾸지 않고 프로필만 제거).
- **모니터 색 프로필**: 창이 있는 모니터에 광색역 색 프로필(Display P3·Adobe RGB 등, Windows 설정 > 디스플레이 > 색 프로필)이 지정되어 있으면 이미지를 그 모니터의 색 공간으로 직접 변환해 보여 줍니다. P3 사진은 P3 모니터에서 원래 채도 그대로, 프로필 없는 sRGB 사진은 광색역 모니터에서도 과포화 없이 보입니다. 창을 다른 모니터로 옮기면 바로 다시 맞춥니다. 모니터가 HDR 모드이거나 Windows 자동 색 관리가 켜져 있으면 Windows가 색을 맞추므로 뷰어는 sRGB로 둡니다. 화면 표시에만 쓰이며 저장·변환·썸네일 결과는 모니터와 무관합니다. `--trace`에 `monitor colour:` 줄로 판단 결과가 남습니다.
- **압축파일(ZIP/CBZ, 7z/CB7)**: 만화 두 쪽 보기를 지원하며, 7z는 페이지가 들어 있는 압축 블록만 해제합니다. 경로 탈출(`..`, `C:`, `/` 시작) 항목은 무시합니다. 항목당 최대 1 GiB, 7z 헤더는 해제 후 17 MiB(사전 16 MiB), 압축 사전은 최대 1 GiB까지 허용합니다.
- **SVG**: 문서 안의 `data:` 내장 이미지만 그리며, 외부 파일이나 네트워크 경로(`\\서버\...`)는 읽지 않습니다.

---

## 전체 단축키와 키맵

한글 입력 상태(IME 한글 모드)에서도 `R`·`F`·`D` 같은 한 글자 단축키가 그대로 동작합니다(뷰어 창에서는 IME를 끕니다).

| 키 | 동작 |
|---|---|
| `Ctrl+O` | 파일 열기 |
| 파일·폴더 끌어다 놓기 | 열기 (폴더·압축파일은 첫 이미지부터) |
| `→`, `Space`, `PageDown` / `←`, `Backspace`, `PageUp` | 다음 / 이전 (누르고 있으면 빠른 넘김) |
| 마우스 앞으로 / 뒤로 버튼 | 다음 / 이전 |
| `Home` / `End` | 처음 / 마지막 |
| `R`, `Ctrl+R` / `L`, `Ctrl+L` | 시계 / 반시계 방향 회전 |
| `H` / `V` | 좌우 / 상하 뒤집기 |
| `Shift+드래그`, `C` 또는 `Enter` | 영역 선택, 선택 영역으로 자르기 |
| `Ctrl+Z` / `Ctrl+Y` | 실행 취소 / 다시 실행 |
| `Ctrl+S` / `Ctrl+Shift+S` | 저장 / 다른 이름으로 저장 |
| `Ctrl+E` | 확장자 바로잡기 (파일 내용의 실제 형식에 맞춰 이름 변경) |
| `Ctrl+B` | 일괄 변환 창 |
| `Ctrl+Shift+B` | 이 파일 변환 (일괄 변환 창을 지금 보는 파일 하나로 열기) |
| `Delete` | 휴지통으로 옮기기 (기본값: 확인 대화상자 표시) |
| `Ctrl+C` | 이미지 복사 (편집 적용, 투명도 유지) |
| `Ctrl+Alt+C` | 파일 복사 |
| `Ctrl+Shift+C` | 경로 복사 |
| `Ctrl+Shift+E` | 폴더에서 보기 (탐색기에서 선택) |
| `F`, `Ctrl+0` | 창에 맞춤 |
| `1`, `Ctrl+1` | 100% (원래 크기) |
| `↑` / `↓` | 창보다 긴 이미지를 창 높이의 1/8씩 스크롤 |
| `+`, `=`, `Ctrl++` / `-`, `Ctrl+-` | 확대 / 축소 |
| 휠 | 커서 기준 확대·축소 (설정에서 사진 넘기기로 전환 시 `Ctrl+휠`이 확대·축소) |
| 드래그 | 이동 |
| 더블클릭 | 맞춤 ↔ 100% |
| `F11`, `Alt+Enter` | 전체 화면 |
| `D` / `Shift+D` | 두 쪽 보기 / 읽는 방향 전환 |
| `E` | 편집 패널 (밝기·대비·채도·감마, 크기 변경, 저장 품질) |
| `P` | 애니메이션(GIF·WebP·APNG·JPEG XL) 재생 / 일시정지 |
| `.` / `,` | 다음 / 이전 프레임 (일시정지 후 프레임 단위 이동) |
| `Ctrl+M` | 메뉴 표시줄 보이기 / 숨기기 (`Alt`·`F10`으로도 접근) |
| `Tab` | 플로팅 도구 모음(하단 캡슐 바·좌우 화살표) 보이기 / 숨기기 |
| `I` | 이미지 정보 창 (도구 모음의 `ⓘ` 단추와 같음; 아래 [이미지 정보 창](#이미지-정보-창-i)) |
| 우클릭 | 전체 명령 메뉴 |
| `F2` | 설정 |
| `F1` | 단축키 도움말 |
| `Shift+F1` | 프로그램 정보 (버전, 설정·로그 폴더) |
| `Esc` | 선택 해제 → 전체 화면 해제 → 종료 |
| `Ctrl+W`, `Ctrl+Q` | 종료 |

### 저장 안전 규칙 (`Ctrl+S`)

- 실제 파일 내용 형식으로 저장합니다(예: 이름이 `.jpg`인 WebP는 WebP 그대로 저장).
- 애니메이션(첫 프레임만 저장되므로 원본 보호), 압축파일 안의 페이지, 쓰기 미지원 형식(HEIC·RAW 등), 부동소수점 이미지는 제자리 저장 대신 이유를 알리고 **다른 이름으로 저장**을 엽니다.
- 저장 진행 중에는 추가 편집·이름 바꾸기를 막고, 넘기기·열기·종료 요청은 저장 완료 후 이어서 처리합니다.

### 단축키 변경 (`keymap.toml`)

`%APPDATA%\image-viewer\keymap.toml` (`--keymap <파일>`로 다른 경로 지정):

```toml
[bindings]
"Q" = "app.quit"
"F" = ""                        # 기본 바인딩 해제
"Ctrl+WheelDown" = "nav.next"   # 마우스: WheelUp, WheelDown, Mouse4(뒤로), Mouse5(앞으로)
```

---

## 이미지 정보 창 (`I`)

`I`, 플로팅 도구 모음의 `ⓘ` 단추, 또는 우클릭·보기 메뉴의 **이미지 정보**로 엽니다. 창을 연 채 사진을 넘기면 새 사진의 정보로 바로 바뀝니다. 정보는 창이 열려 있을 때만 읽으므로 평소 넘기기 속도에는 영향이 없습니다.

| 탭 | 내용 |
|---|---|
| AI 생성 정보 | 왼쪽: 생성기·모델·시드·스텝·CFG·CFG 리스케일·샘플러·노이즈 스케줄·해상도·Variety+·SMEA/DYN·UC 프리셋·품질 태그·캐릭터 위치·바이브·정보 출처, **시드 복사**·**파라미터 복사**. 오른쪽: 프롬프트(NAIS3 파트가 있으면 `[고정]`·`[가변]`·`[디테일]`·`[전체 프롬프트]`), 네거티브 프롬프트(UC), 캐릭터 프롬프트(`#1 (0.30, 0.50)` 위치와 캐릭터별 UC). 각 칸의 **복사** 단추 |
| 파일 · EXIF | 이름·경로·파일 크기·형식·디코더, 크기·색 깊이·투명도·프레임 수·방향·색 프로필 이름·다이내믹 레인지(SDR, HDR PQ/HLG, Ultra HDR 게인 맵, 부동소수점), 카메라 EXIF(제조사·모델·렌즈·촬영 날짜·노출·조리개·ISO·초점 거리·소프트웨어·만든 사람·저작권·GPS·고도) |
| 원본 | 파일의 모든 텍스트 메타데이터(PNG `tEXt`·`zTXt`·`iTXt`, JPEG 주석, EXIF 텍스트 필드, 스텔스 원문)와 XMP. JSON은 들여쓰기해 보여 주고 **전체 복사**로 한 번에 복사 |

AI 정보는 다음 순서로 찾습니다.

1. NovelAI PNG 텍스트 청크(`Comment` JSON + `Description`·`Software`·`Source`)와 NAIS3의 `nais3-params`/`nais2-params`(JSON 또는 base64 JSON의 `promptParts`)
2. WebP·JPEG의 EXIF `UserComment`·`ImageDescription`·`XPComment` 또는 XMP에 든 NovelAI JSON
3. Stable Diffusion WebUI(A1111·Forge) `parameters`(PNG 청크 또는 EXIF `UserComment`), ComfyUI `prompt`·`workflow`
4. 스텔스 정보: PNG와 무손실 WebP 픽셀의 최하위 비트. 열 단위(x 바깥, y 안쪽)로 읽은 비트를 MSB부터 묶어 `stealth_pngcomp`(gzip)·`stealth_pnginfo`(평문) 알파판, `stealth_rgbcomp`·`stealth_rgbinfo` RGB판을 찾고, 32비트 길이 뒤의 JSON(또는 WebUI `parameters`)을 읽음. 뷰어는 이미 디코드한 픽셀을 넘겨 파일을 다시 디코드하지 않음. 손실 WebP·JPEG는 최하위 비트가 남지 않아 찾지 않음

손상된 압축 데이터나 잘못된 JSON은 오류 없이 건너뛰고 원본 탭에 원문을 남깁니다.

## 설정 (`settings.toml`)

설정은 `F2` 또는 `%APPDATA%\image-viewer\settings.toml` (`--settings <파일>`로 다른 파일 지정)에서 관리합니다. 바꾼 값은 바로 미리 적용되며 **저장**(Enter)으로 기록, **취소**(Esc/X/F2)로 되돌립니다.

| 탭 | 항목 | `settings.toml` 키와 값 (기본값 먼저) |
|---|---|---|
| 일반 | 언어 | `language = "ko"` / `"en"` |
| 일반 | 시작할 때 창 | `startup_window = "remember"` / `"maximized"` / `"fullscreen"` |
| 일반 | 휠로 사진 넘기기 | `wheel_navigates = false` |
| 일반 | 휴지통으로 옮기기 전에 묻기 | `confirm_delete = true` |
| 일반 | 연결 프로그램·탐색기 썸네일 등록, 업데이트 확인 | 즉시 실행 (파일에 저장하지 않음) |
| 보기 | 열 때 크기 | `zoom_on_open = "fit"` / `"fit_enlarge"` / `"fit_width"` / `"actual_size"` |
| 보기 | 배경색 | `background = [26, 26, 28]` |
| 보기 | 픽셀을 선명하게 보일 배율 | `nearest_above_zoom = 3.0` (1–64) |
| 보기 | 두 쪽 보기를 오른쪽에서 왼쪽으로 | `spread_right_to_left = true` |
| 보기 | 움직이는 이미지의 프레임 번호 표시 | `frame_counter = true` |
| 보기 | HDR 모니터에서 HDR 이미지 하이라이트 표시 | `hdr_output = true` |
| 보기 | 시작할 때 플로팅 도구 모음 표시 (`Tab`으로 언제든 켜고 끔) | `floating_hud = false` |
| 보기 | 테마 (설정·편집·도움말·일괄 변환 창, 메뉴, 플로팅 도구 모음) | `theme = "system"` / `"dark"` / `"light"` |
| 탐색 | 정렬 기준 / 거꾸로 정렬 | `sort = "name"` / `"modified"` / `"size"`, `sort_descending = false` |
| 탐색 | 폴더 끝에서 | `at_end = "wrap"` / `"stop"` / `"next_folder"` |
| 탐색 | 미리 읽을 장수 / 캐시 메모리 (MiB, 재시작 후 적용) | `prefetch_count = 6` (0–32), `cache_mib = 1024` (64–65536) |
| 저장 | 저장 품질 (JPEG·WebP·AVIF·JPEG XL) | `save_quality = 90` (1–100) |

- 창 위치·크기·최대화 상태는 설정 파일 옆의 `window.toml`에 따로 저장됩니다(`settings.toml`을 덮어쓰지 않아 수동 편집과 주석이 유지됩니다).
- 읽지 못한 `settings.toml`은 저장 시 `settings.toml.bak`(`.bak2`, …)으로 백업한 뒤 원자적으로 새로 씁니다.
- 구버전의 `wrap = true / false`는 `at_end = "wrap"` / `"stop"`으로 자동 해석합니다.
- `theme = "system"`은 Windows 설정 > 개인 설정 > 색의 앱 모드(다크/라이트)를 따르며, 앱 모드를 바꾸면 열려 있는 창도 바로 바뀝니다. 고대비 모드에서는 테마와 관계없이 시스템 색을 씁니다.

---

## 일괄 변환 세부 옵션

`Ctrl+B` 일괄 변환 창과 `iv convert` CLI는 동일한 변환 엔진을 사용합니다.

- **대상 선택**: 폴더(하위 폴더 포함 가능), 단일 파일, 압축파일(ZIP·7z·CBZ·CB7), 압축파일 안의 페이지 하나 모두 지원합니다. `Ctrl+Shift+B`(이 파일 변환)는 지금 보는 파일을 대상으로, 압축파일 안의 페이지면 압축파일이 있는 폴더를 저장 위치로 채워 엽니다. 디스크의 파일을 변환하므로 저장하지 않은 편집은 들어가지 않으며, 그럴 때는 창 아래에 그렇게 표시됩니다.
- **저장 위치**: 비워 두면 원본 옆에 저장하며, 이미 같은 이름의 파일이 있으면 덮어쓰기 설정이 꺼져 있을 때 건너뜁니다(중단 후 같은 설정으로 다시 시작하면 남은 파일만 이어서 변환).
- **형식별 세부 옵션** (`iv convert --opt 이름=값`):
  - **AVIF**:
    - `speed` (`1–10`, 기본 `6`): 낮을수록 느리고 작음
    - `depth` (`8`/`10`, 기본 `8`): 10비트는 그러데이션이 매끄러움
    - `subsampling` (`444`/`422`/`420`, 기본 `444`): `420`은 호환성이 가장 넓고 작음
    - `alpha_quality` (`0–100`, 기본 `0` = 품질과 동일)
  - **JPEG XL**:
    - `effort` (`1–9`, 기본 `7`)
    - `lossless_jpeg` (`true`/`false`, 기본 `true`): JPEG 원본을 무손실 재압축
    - `modular` (`auto`/`vardct`/`modular`, 기본 `auto`): 손실 인코딩 부호화 방식
    - `progressive` (`true`/`false`, 기본 `false`): 점진적 디코딩
    - `decoding_speed` (`0–4`, 기본 `0`): 높을수록 빠른 디코딩
    - `photon_noise` (`0–25600`, 기본 `0`): 필름 입자(ISO)
  - **PNG**:
    - `compression` (`fast`/`default`/`best`, 기본 `default`)

---

## JPEG XL 저장

JPEG XL 인코더는 참조 구현 `libjxl 0.13`을 정적으로 내장합니다(디코딩은 순수 Rust `jxl`(jxl-rs)를 우선 쓰고, 증명하지 못한 파일은 `jxl-oxide`로 폴백합니다).

| 옵션 | 범위 | 기본 | 설명 |
|---|---|---|---|
| `quality` | `1–100` | `90` | `libjxl` 거리로 변환(`90 → 1.0`, `75 → 2.35`, `100`은 무손실) |
| `lossless` | `true`/`false` | `false` | 픽셀 그대로 무손실 인코딩 |
| `effort` | `1–9` | `7` | 높을수록 느리고 작음 |
| `lossless_jpeg` | `true`/`false` | `true` | JPEG 원본의 DCT 계수와 복원 정보(`jbrd`)를 무손실로 재압축 |
| `modular` | `auto`/`vardct`/`modular` | `auto` | 손실 부호화 방식 (무손실은 항상 Modular) |
| `progressive` | `true`/`false` | `false` | 점진적 디코딩 (`cjxl --progressive`와 동일) |
| `decoding_speed` | `0–4` | `0` | 높을수록 빠른 디코딩 |
| `photon_noise` | `0–25600` | `0` | 필름 노이즈(ISO, `0`은 없음) |

- **JPEG 무손실 재압축**: 편집하지 않거나 회전·뒤집기만 한 JPEG을 `.jxl`로 변환하면 픽셀을 풀지 않고 DCT 계수를 그대로 담아 보통 20–30% 작아집니다. 이렇게 만든 `.jxl`을 `--to jpg`로 되돌리면 원본 JPEG과 바이트 단위로 동일하게 복원됩니다.
- **뷰어 제자리 저장**: `.jxl` 파일에 `Ctrl+S`를 누르면 반복 저장 시 화질 저하를 막기 위해 항상 무손실로 기록합니다.

---

## 명령줄 도구 (`iv.exe` / `image-viewer.exe`)

```bash
# 형식·진단·벤치마크
iv formats                                    # 등록된 디코더 목록
iv probe <파일|폴더>                           # 형식·크기·방향 및 확장자 불일치 표시
iv bench <파일|폴더>                           # probe / preview / decode 속도 측정
iv fix-ext --dry-run <파일|폴더>               # 내용과 다른 확장자 확인 (플래그 제외 시 변경)

# 일괄 변환
iv convert --to webp --opt quality=82 --max 1920 --out out <파일|폴더>
iv convert --to webp --out out --tree --jobs 4 <폴더>
iv convert --to jpg --no-metadata --out out <파일|폴더>
iv convert --to jxl --out out <JPEG 파일|폴더>                  # JPEG 무손실 재압축
iv convert --to jpg --out back <JPEG XL 파일>                  # 원본 JPEG 복원
iv convert --to avif --opt quality=60 --opt speed=4 --opt depth=10 --opt subsampling=420 <파일|폴더>
iv convert --to jxl --opt progressive=true --opt decoding_speed=2 <PNG 등>

# 뷰어 실행 옵션
image-viewer <파일|폴더>                       # 뷰어 실행 (--trace: 시작 시간 출력, --no-activate: 포커스 미탈취)
image-viewer --version                        # 버전 출력 (`iv --version` 동일)
image-viewer --check-update                   # 최신 릴리스 확인 (창 없음, 실패 시 종료 코드 1)
image-viewer --register / --unregister        # 연결 프로그램·기본 앱 등록/해제 (현재 사용자)
image-viewer --register-thumbnails / --unregister-thumbnails   # 탐색기 썸네일 등록/해제
```

---

## 기본 뷰어 · 탐색기 썸네일 · 업그레이드 세부

- **연결 프로그램 등록**: 현재 사용자(`HKEY_CURRENT_USER`)에만 기록하므로 관리자 권한이 필요 없습니다. Windows 정책상 기본 앱 선택은 **기본 앱 설정…** 화면에서 직접 지정해야 합니다.
- **탐색기 썸네일**: `image_viewer_thumbs.dll`은 Windows가 기본으로 그리지 못하는 형식(TGA·PNM·EXR·HDR, CBZ/CB7 표지, 코덱 미설치 AVIF·JPEG XL·QOI·SVG 등)만 골라 등록하며, 이미 다른 처리기가 있는 확장자는 건드리지 않습니다. 탐색기 별도 프로세스(`dllhost.exe`)에서 동작하므로 손상된 파일로 인해 탐색기가 종료되지 않습니다.
- **이동·업그레이드 시 경로 자동 복구**: 포터블 폴더를 새 위치로 옮기고 이전 폴더를 삭제한 뒤 새 `image-viewer.exe`를 실행하면, 삭제된 경로를 가리키던 연결 프로그램·썸네일 등록을 자동으로 현재 실행 파일로 갱신합니다(이전 폴더가 남아 있거나 `--settings`를 별도로 지정한 경우에는 건드리지 않습니다).
- **업데이트 확인**: 자동·주기 확인을 하지 않습니다. 버튼을 누르거나 `--check-update`를 실행할 때만 GitHub API에 `User-Agent: image-viewer/<버전>`만 보내 확인합니다(쿠키·자격 증명·사용 기록 전송 없음).

---

## 진단 로그 · 크래시 기호 분석

- 진단 로그는 `%LOCALAPPDATA%\image-viewer\image-viewer.log`에 오류가 있을 때만 기록됩니다(256 KiB 초과 시 다음 실행에서 초기화).
- 비정상 종료 시 `%LOCALAPPDATA%\image-viewer\crash.log`에 백트레이스를 저장합니다. 릴리스의 `…-symbols.zip`(.pdb)과 저장소의 `scripts/symbolize.ps1`로 함수명과 줄 번호를 복원할 수 있습니다:

```powershell
pwsh -File scripts/symbolize.ps1 -CrashLog <crash.log> -Exe <image-viewer.exe> -Symbols <기호 폴더>
```

---

## 릴리스 만들기

1. `Cargo.toml`의 `version`을 올리고 `Cargo.lock`을 갱신한 뒤, `CHANGELOG.md`에 `## [버전]` 절을 작성합니다.
2. `v<버전>` 태그를 푸시하면 [`.github/workflows/release.yml`](../.github/workflows/release.yml)이 테스트·패키징·GitHub 릴리스 게시까지 자동으로 수행합니다.
3. 로컬에서 동일한 패키징과 검증을 실행하려면:

```powershell
pwsh -File scripts/package.ps1 -Jobs 3   # 출력: target/dist/
```

`scripts/package.ps1`은 `LICENSE` 존재 여부, 태그·버전·`CHANGELOG.md`·`rust-version` 일치, 빌드 경로 제거(`--remap-path-prefix`), 정적 C 런타임 검증, `THIRD-PARTY-NOTICES.txt` 생성을 순서대로 확인합니다.
