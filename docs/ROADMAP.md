# image-viewer 개선 로드맵

`v0.4.0` 이후의 단계별 개선 계획입니다.

## 1단계: 안정성 · 테스트 · 저장소 위생 정비 (완료)

- [x] `Source::read_all()` 로컬 파일 크기 상한(`MAX_SOURCE_BYTES`, 1 GiB) 도입 및 경계 테스트
- [x] `iv-cli` 종단간 통합 테스트 추가 (`--version`, `formats`, `probe`, `convert`, `fix-ext`, 오류 종료 코드)
- [x] `iv-win` 테스트 빌드의 `LNK4199`(`/DELAYLOAD:winhttp.dll`) 링커 경고 해소 (`[[bin]] test = false`)
- [x] GitHub Actions `actions/upload-artifact`를 Node 24 지원 버전(`v7`)으로 갱신
- [x] 병합 완료된 구 브랜치 및 깨끗한 워크트리 정리

## 2단계: `iv-win` UI 구조 리팩터링 · Win11 다크/Mica·Acrylic 통일 (완료)

- [x] `crates/iv-win/src/win/app.rs`(3,212줄)를 5개 서브모듈(`mod`, `aux_windows`, `editing`, `actions`, `render`)로 분할
- [x] `crates/iv-win/src/win/batch_window.rs`(2,070줄)를 7개 서브모듈(`mod`, `create`, `layout`, `list`, `preview`, `form`, `wndproc` + `tests/`)로 분할
- [x] Win11 DWM 창 장식 통합(`theme::style_window`: Mica/Acrylic 백드롭, 둥근 모서리, 메인 창 제목 표시줄 배경색 실시간 연동, 다크 컨텍스트 메뉴)
- [x] 편집 패널(`panel.rs`) · 단축키 도움말(`help.rs`) 다크 룩 통일 및 WinUI 3 스타일 커스텀 트랙바(슬라이더) 적용
- [x] 메인 뷰어 반투명 Acrylic 스타일 CPU 플로팅 HUD(`hud.rs`, 하단 캡슐 바·좌우 화살표·HDR 배지·`floating_hud` 설정 토글)

## 3단계: 실생활 HDR · 광색역 완성 (완료)

- [x] **3-1**: 10/12-bit PQ · HLG AVIF(`colr`/`nclx`) 및 PNG `cICP` HDR 출력 지원 (`iv-codec/src/cicp.rs`, 광색역 SDR 코드 포인트는 만든 ICC로 색 관리)
- [x] **3-2**: Ultra HDR JPEG (ISO 21496-1 Gain Map) 파싱 및 `HdrGain` 경로 연동 (`iv-codec/src/ultrahdr.rs`, MPF·XMP `hdrgm`·ISO 이진, 잘못된 게인맵은 SDR JPEG 그대로)
- [x] **3-3**: Windows 모니터 ICC 프로필 기반 광색역(Display P3 · Adobe RGB) 색 관리 (`iv-codec` `DisplayProfile`·`to_display`, `iv-win/src/win/monitor_icc.rs`, 화면 전용: 저장·변환·썸네일은 sRGB 그대로, 모니터가 HDR·자동 색 관리면 Windows에 맡김)

## 4단계: 배포 경량화 · 편의 기능 고도화 (선택)

- [ ] 코덱 디코더/인코더 분리 또는 CLI 통합을 통한 설치 바이너리 용량 절감
- [x] 이미지 상세 정보 창(해상도·색공간·HDR 여부·EXIF 촬영 정보) + NovelAI/NAIS3·스텔스 LSB·WebUI·ComfyUI AI 생성 정보 (`iv-codec` `metadata`·`ai_meta`, `iv-win/src/meta.rs`·`win/meta_window.rs`, `I` / HUD `ⓘ`)
- [ ] 실물 카메라 RAW 파일(CR2/CR3·NEF·ARW·DNG) 디코드·방향·미리 보기 검증
