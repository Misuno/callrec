{
  lib,
  rustPlatform,
  pkg-config,
  cmake,
  pipewire,
  flac,
  makeWrapper,
  sherpa-onnx,
  onnxruntime,
  zstd,
  bzip2,
  xz,
  oniguruma,
  # CUDA variant (flake output `cuda`): the toolkit, the environment that
  # ct2rs-sys needs and the link flags for cuDNN, cuBLAS and the driver.
  cudaSupport ? false,
  cudaPackages ? null,
  cudaEnv ? { },
  cudaRustflags ? "",
}:

# The sherpa-onnx crate talks to the C library through a struct layout that
# changes between releases: a mismatch crashes at run time, not at build time.
assert lib.assertMsg (sherpa-onnx.version == "1.13.8")
  "callrec pins the sherpa-onnx crate to 1.13.8 (Cargo.toml), nixpkgs has ${sherpa-onnx.version}: update both";

rustPlatform.buildRustPackage {
  pname = "callrec";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./clippy.toml
      ./src
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [
    pkg-config
    # The pipewire crate generates bindings via bindgen
    rustPlatform.bindgenHook
    # ct2rs builds CTranslate2
    cmake
    makeWrapper
  ] ++ lib.optional cudaSupport cudaPackages.cuda_nvcc;

  buildFeatures = lib.optional cudaSupport "cuda";

  buildInputs = [
    pipewire
    sherpa-onnx
    onnxruntime
    # nixpkgs makes these -sys crates link the system library (found via
    # pkg-config) instead of building their own copy: zstd, bzip2, xz for
    # sherpa-onnx-sys's build script, oniguruma for the ct2rs tokenizer.
    zstd
    bzip2
    xz
    oniguruma
  ];

  # sherpa-onnx is linked dynamically; the crate version must match nixpkgs.
  # --exclude-libs: the protobuf inside ct2rs must not override the one that
  # onnxruntime uses.
  env = {
    SHERPA_ONNX_LIB_DIR = "${sherpa-onnx}/lib";
    RUSTFLAGS =
      "-L native=${onnxruntime}/lib -C link-arg=-Wl,-rpath,${onnxruntime}/lib -C link-arg=-Wl,--exclude-libs,ALL"
      + lib.optionalString cudaSupport " ${cudaRustflags}";
  } // lib.optionalAttrs cudaSupport cudaEnv;

  # Tests spawn the real `flac` encoder
  nativeCheckInputs = [ flac ];

  postInstall = ''
    wrapProgram $out/bin/callrec --prefix PATH : ${lib.makeBinPath [ flac ]}
  '';

  # The driver (libcuda) and cuBLAS are loaded with dlopen, so the fixup's
  # rpath shrinking drops them: without libcuda the GPU reports "driver
  # version is insufficient" and Whisper falls back to the CPU.
  postFixup = lib.optionalString cudaSupport ''
    patchelf --add-rpath /run/opengl-driver/lib:${lib.getLib cudaPackages.libcublas}/lib \
      $out/bin/.callrec-wrapped
  '';

  meta = {
    description = "TUI call recorder: default mic and speaker into one stereo FLAC";
    homepage = "https://github.com/Misuno/callrec";
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
    mainProgram = "callrec";
  };
}
