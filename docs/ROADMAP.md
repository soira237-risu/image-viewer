# image-viewer 개선 로드맵

`v0.4.0` 이후의 단계별 개선 계획입니다.

## 1단계: 안정성 · 테스트 · 저장소 위생 정비 (완료)

- [x] `Source::read_all()` 로컬 파일 크기 상한(`MAX_SOURCE_BYTES`, 1 GiB) 도입 및 경계 테스트
- [x] `iv-cli` 종단간 통합 테스트 추가 (`--version`, `formats`, `probe`, `convert`, `fix-ext`, 오류 종료 코드)
- [x] `iv-win` 테스트 빌드의 `LNK4199`(`/DELAYLOAD:winhttp.dll`) 링커 경고 해소 (`[[bin]] test = false`)
- [x] GitHub Actions `actions/upload-artifact`를 Node 24 지원 버전(`v7`)으로 갱신
- [x] 병합 완료된 구 브랜치 및 깨끗한 워크트리 정리

## 2단계: `iv-win` UI 구조 리팩터링

- [ ] `crates/iv-win/src/win/app.rs`를 책임별 서브모듈(`navigation`, `editing`, `saving`, `batch`, `view`)로 분할
- [ ] `crates/iv-win/src/win/batch_window.rs`의 레이아웃·목록·미리 보기 로직 분리
- [ ] 모달 중첩 메시지 루프 재진입 상태 전이 정리 및 회귀 테스트 보강

## 3단계: 실생활 HDR · 광색역 완성 (`v0.5.0` 목표)

- [ ] **3-1**: 10/12-bit PQ · HLG AVIF(`colr`/`nclx`) 및 PNG `cICP` HDR 출력 지원
- [ ] **3-2**: Ultra HDR JPEG (ISO 21496-1 Gain Map) 파싱 및 `HdrGain` 경로 연동
- [ ] **3-3**: Windows 모니터 ICC 프로필 기반 광색역(Display P3 · Adobe RGB) 색 관리

## 4단계: 배포 경량화 · 편의 기능 고도화 (선택)

- [ ] 코덱 디코더/인코더 분리 또는 CLI 통합을 통한 설치 바이너리 용량 절감
- [ ] 이미지 상세 정보 창(해상도·색공간·HDR 여부·EXIF 촬영 정보)
- [ ] 실물 카메라 RAW 파일(CR2/CR3·NEF·ARW·DNG) 디코드·방향·미리 보기 검증
