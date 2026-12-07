# AGENTS.md

이 저장소에서 작업하는 코딩 에이전트(Claude Code, Codex 등)를 위한 규칙. 사람에게도 그대로 유효함.

프로젝트: Rust로 만든 작고 빠른 Windows 이미지 뷰어. 구조와 개발 단계는 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), 사용법은 [README.md](README.md).

## 빌드 환경

- Rust stable (MSVC, 1.98 이상 — `Cargo.toml`의 `rust-version`), Visual Studio 2022 Build Tools, NASM (`rav1d` 어셈블리)
- CMake: JPEG XL 인코더(libjxl, `crates/iv-libjxl`)를 빌드함. PATH에 없으면 `iv-libjxl`의 build.rs가 Visual Studio(Build Tools)의 C++ 워크로드에 들어 있는 CMake를 `vswhere`로 찾아 씀 (`CMAKE` 환경 변수가 있으면 그것을 씀)
- NASM이 PATH에 없으면 bash에서 (CMake 경로는 없어도 되지만 `cmake`를 직접 쓸 때를 위해 함께 둠): `export PATH="$HOME/.cargo/bin:$(cygpath "$LOCALAPPDATA")/bin/NASM:/c/Program Files (x86)/Microsoft Visual Studio/2022/BuildTools/Common7/IDE/CommonExtensions/Microsoft/CMake/CMake/bin:$PATH"`
- libjxl은 `gamut-jxl-sys`가 아니라 `iv-libjxl`의 build.rs가 기본 MSVC 도구 집합으로 빌드함 (`gamut-jxl-sys`/`jpegxl-src`는 선택 구성 요소인 ClangCL 도구 집합을 요구함). 그래서 `.cargo/config.toml`의 `GAMUT_JXL_SYS_SKIP_NATIVE=1`과 그 빌드의 "will not link (check-only)" 경고는 정상
- 메모리가 빠듯하면 `-j 3`처럼 병렬 작업 수를 줄일 것 (커밋 메모리 부족 시 rustc가 0xC0000409로 죽음)

## 표준 명령 — 항상 워크스페이스 전체 범위로

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked --no-fail-fast
```

- `-p <크레이트>`로 일부만 빌드하면 기능(feature) 조합이 달라져 같은 의존성이 한 벌 더 생김. 빠른 확인용으로는 써도 되지만, 기본은 `--workspace`
- 릴리스 빌드(`--release`)는 속도·메모리 측정이나 실행 파일 확인이 필요할 때만. 결과물이 5 GB 이상
- 배포용 zip은 `pwsh -File scripts/package.ps1 -Jobs 3` (README "릴리스 만들기"). 경로를 지우는 플래그가 달라 `target/package-build`에 따로 빌드하고, 성공하든 중간에 실패하든 끝나면 지움 (강제 종료로 남은 것은 `scripts/cache.ps1`이 지움)
- 커밋 전에는 위 세 명령이 모두 통과해야 함

## 디스크 사용 규칙 (중요)

Cargo는 옛 빌드 결과물을 지우지 않는다(rust-lang/cargo#13136). 의존성 버전·기능 조합·프로필·컴파일러가 바뀔 때마다 새 유닛 폴더(`target/<프로필>/build/<패키지>/<해시>/`)가 옆에 쌓인다. 이 저장소에서 `target/debug`가 51 GB까지 커져 C: 드라이브를 가득 채운 적이 있다. 드라이브는 하나뿐이므로 다음 구조로 막는다.

1. **정리 스크립트 [scripts/cache.ps1](scripts/cache.ps1)** — 표준 명령(`build`·`clippy`·`check` `--workspace --all-targets`)이 지금 쓰는 유닛을 Cargo의 JSON 출력과 하드 링크로 정확히 찾아내고, 그 밖의 유닛만 지운다. 정리 직후 표준 명령은 아무것도 다시 컴파일하지 않는다. 최신 상태에서 4초 정도

   ```bash
   pwsh -File scripts/cache.ps1           # 오래된 결과물 정리 + 크기 보고
   pwsh -File scripts/cache.ps1 -DryRun   # 지울 목록만 보기
   pwsh -File scripts/cache.ps1 -Report   # 크기만 (cargo 실행 없음)
   pwsh -File scripts/cache.ps1 -Clean    # target/ 통째 삭제 (디스크가 가득 차 빌드조차 안 될 때)
   ```

   - 자동 실행: `.claude/settings.json`의 SessionStart 훅이 세션마다 백그라운드로 `-Auto`를 돌린다 (target 15 GB 초과 또는 여유 30 GB 미만일 때만 정리)
   - 에이전트는 **긴 작업(의존성·기능·프로필 변경, `-p` 빌드 여러 번)을 마치면 직접 한 번 실행**한다
   - 다른 cargo/rustc가 돌고 있거나 명령이 실패하면 아무것도 지우지 않는다 (종료 코드 2)
   - 증분 컴파일 캐시(`target/debug/incremental`)는 살아 있는 유닛과 함께 쓰인 것(그 유닛의 fingerprint 직전 몇 분 안)만 남긴다. 버전을 올릴 때마다 우리 크레이트 전부의 캐시가 한 벌씩 새로 생겨, 이전에는 일주일 만에 1000개·18 GB가 쌓였다
   - 릴리스 빌드는 7일 동안 안 쓰면 통째로 지운다. 계속 쓰는 중이면 `-IncludeRelease`로 같은 방식 정리
   - `target/package-build`: 패키지 실행이 강제 종료돼 남은 것(`.package-run`의 프로세스가 없고 `.package-kept` 표시도 없음)은 바로, `-KeepBuild`로 남긴 것은 7일 동안 안 쓰면 지운다. 실행 중인 패키지 빌드는 건드리지 않는다
   - `target/dist`: 가장 최근에 만든 버전의 zip만 남기고 이전 버전과 중단된 실행의 임시 폴더를 지운다. 이 두 가지는 cargo 명령이 필요 없어 `-Auto`가 한도 아래일 때도 정리한다

2. **의존성 기능은 워크스페이스에서만 정한다.** 멤버 크레이트의 `Cargo.toml`에서 `features = [...]`를 덧붙이지 않고 루트 `[workspace.dependencies]`에 합친다. 테스트 전용 기능도 만들지 않는다(테스트에서만 켜지는 기능은 그 크레이트와 위쪽 전부를 두 번 빌드하게 만든다 — 7z 테스트는 그래서 만들어 둔 픽스처 `testdata/archive/book.cb7`를 읽는다)

3. **빌드 범위는 `--workspace`가 기본.** `-p`로 일부만 빌드하면 다른 멤버가 켜던 간접 기능(예: zip → flate2 → png → image)이 빠져 큰 의존성이 한 벌 더 생긴다. 빠른 확인용으로는 괜찮지만 끝나면 위 스크립트로 정리

4. **빌드 프로필의 디버그 정보를 늘리지 않는다.** 의존성은 `debug = false`, 우리 크레이트는 `debug = "line-tables-only"`(패닉·백트레이스의 줄 번호는 남음). 디버거로 변수를 봐야 하면 로컬에서만 잠시 바꾸고 커밋하지 않는다

5. **빌드 캐시를 한 벌 더 만들지 않는다.** `CARGO_TARGET_DIR` 변경, 다른 위치의 `target/`, 추가 git worktree는 캐시를 통째로 복제한다. 꼭 필요하면 끝난 뒤 그 캐시를 지운다

   - 모든 빌드에 공통인 컴파일러 플래그(C 런타임 정적 링크)는 `.cargo/config.toml`에만 둔다. `RUSTFLAGS`·`CARGO_ENCODED_RUSTFLAGS` 환경 변수는 쓰지 않는다: 설정 파일의 플래그를 덧붙이지 않고 대체하며(정적 CRT가 빠짐), 플래그가 바뀌면 모든 유닛의 지문이 바뀌어 target/이 한 벌 더 생긴다. 한 번만 다른 플래그가 필요하면 `--config`로 덧붙이고 별도 `--target-dir`에 빌드한 뒤 지운다(`scripts/package.ps1`이 그렇게 함)

6. **통합 테스트는 크레이트마다 바이너리 하나.** `tests/`의 파일 하나하나가 모든 코덱을 링크한 실행 파일(수십 MB)이 되므로 새 테스트는 `tests/it/`에 모듈로 넣고 `tests/it/main.rs`에 `mod`를 추가한다. 프로세스 전역 상태를 바꾸는 테스트(`iv-win/tests/crash.rs`의 패닉 훅)만 따로 둔다

7. **예제·벤치마크는 필요할 때만** `--example <이름>`으로 빌드한다 (`crates/iv-win/examples/`, `iv bench`)

8. **큰 테스트 파일은 저장소 밖이나 `testdata/local/`(git 제외)에.** 생성한 이미지·로그는 임시 폴더에 두고 끝나면 지운다. 커밋하는 테스트 데이터는 작고 합성된 것만

9. **증상으로 디스크 부족을 의심할 것:** `no space on device`, `os error 112`, rustc가 메시지 없이 종료 코드 101/0xC0000409로 실패 → `pwsh -File scripts/cache.ps1 -Report`로 확인, 가득 찼으면 `-Clean`

10. **지워도 되는 것은 `target/`뿐.** `~/.cargo`(레지스트리 캐시는 Cargo가 스스로 정리), 사용자 파일, 다른 프로젝트는 건드리지 않는다

## 실제 창 테스트 규칙

사용자가 다른 프로그램(게임 등)을 쓰는 중일 수 있다.

- 뷰어는 항상 `--no-activate`로 띄운다 (포커스를 가져가지 않음)
- 입력은 `PostMessage`로 **뷰어 자신의 창에만** 보내고, 화면은 `PrintWindow`로 **뷰어 창만** 캡처한다. `SendKeys`·전역 키 입력·화면 전체 캡처 금지
- 우클릭 메뉴(창을 앞으로 가져옴), 파일 대화상자, 저장 확인 대화상자는 자동 시험하지 않는다. 편집한 상태로 끝낼 때는 프로세스를 강제 종료해 대화상자가 뜨지 않게 한다
- 시작·표시 시간은 `--trace`(stderr)로 잰다
- 항상 `--settings <임시 파일>`을 준다: 사용자의 `%APPDATA%\image-viewer` 설정을 읽거나 쓰지 않고, 시작할 때 "연결 프로그램" 등록 고치기(실제 `HKCU`에 씀)도 하지 않는다. `--settings` 없이 띄운 뷰어는 사용자의 등록이 없어진 exe를 가리키면 등록을 띄운 exe(`target\...`)로 옮긴다. 레지스트리를 쓰는 테스트는 `HKCU\Software\image-viewer-test-*` 임시 키에서만

## 코드 규칙

- 문서·README는 한국어, 코드·주석·커밋 메시지는 영어
- 화면에 보이는 문구는 `crates/iv-win/src/i18n.rs`의 `Strings`에 한국어·영어 둘 다 추가 (빠지면 컴파일 오류)
- 색·모양·크기는 [DESIGN.md](DESIGN.md)가 기준. 바꿀 때는 그 문서의 "바꿀 때" 순서대로: 문서 → `win/theme.rs`의 `Palette`(창과 컨트롤)·`hud.rs`의 `Style`(이미지 위 HUD) → 값 고정·대비 테스트. 색을 컨트롤 코드에 직접 쓰지 않고 팔레트의 역할로 쓴다
- 디코더·인코더는 `iv-codec`의 레지스트리에, 편집 연산은 `iv-ops`에, 화면 그리기는 `iv-win/src/raster.rs`에. 플랫폼 독립 부분은 창 없이 테스트한다
