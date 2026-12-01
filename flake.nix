{
  description = "callrec — TUI call recorder (Rust + PipeWire + flac)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      # CUDA build of transcription (cargo feature `cuda`, spec 5.8): x86_64 only.
      # The toolkit is unfree, so it comes from its own nixpkgs instance; the
      # default outputs never touch it. 12.8 is the first release with sm_120
      # (RTX 50xx) and its compiler is gcc 14, which nvcc accepts.
      cudaSystem = "x86_64-linux";
      cudaPkgs = import nixpkgs {
        system = cudaSystem;
        config.allowUnfree = true;
      };
      cuda = cudaPkgs.cudaPackages_12_8;

      mkDevShell =
        pkgs: withCuda:
        let
          # nvcc rejects the default gcc; the CUDA shell uses the one CUDA supports.
          mkShell = if withCuda then pkgs.mkShell.override { stdenv = cuda.backendStdenv; } else pkgs.mkShell;
        in
        mkShell ({
          nativeBuildInputs =
            with pkgs;
            [
              # Rust toolchain
              cargo
              rustc
              clippy
              rustfmt
              rust-analyzer

              # pipewire-sys builds bindings via bindgen; the hook sets
              # LIBCLANG_PATH and BINDGEN_EXTRA_CLANG_ARGS
              pkg-config
              rustPlatform.bindgenHook

              # ct2rs builds CTranslate2 with cmake
              cmake
            ]
            ++ pkgs.lib.optional withCuda cuda.cuda_nvcc;

          buildInputs = with pkgs; [
            pipewire
            sherpa-onnx
            onnxruntime
            # Same system libraries as the package (default.nix)
            zstd
            bzip2
            xz
            oniguruma
          ];

          packages = with pkgs; [
            # Runtime: FLAC encoder fed via stdin
            flac
            # Manual acceptance checks: ffprobe / ffplay, pw-record / pw-dump / pw-link
            ffmpeg
            # JSON parsing in Claude Code hooks (.claude/hooks)
            jq
            pipewire
            wireplumber
          ];

          # sherpa-onnx is linked dynamically against the nixpkgs build.
          SHERPA_ONNX_LIB_DIR = "${pkgs.sherpa-onnx}/lib";
          # --exclude-libs: the protobuf inside ct2rs must not override the one
          # onnxruntime uses (segfault in onnxruntime start-up otherwise).
          RUSTFLAGS =
            "-L native=${pkgs.onnxruntime}/lib -C link-arg=-Wl,-rpath,${pkgs.onnxruntime}/lib -C link-arg=-Wl,--exclude-libs,ALL"
            + pkgs.lib.optionalString withCuda " ${cudaRustflags}";

          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          RUST_BACKTRACE = "1";

          # sherpa-onnx-sys copies its read-only .so files into target/ and
          # panics if a copy exists already. The binary does not need them:
          # its rpath points into the Nix store.
          shellHook = ''
            find target target-cuda -maxdepth 3 \( -name 'libsherpa-onnx*.so*' -o -name 'libonnxruntime*.so*' \) -delete 2>/dev/null || true
          '';
        } // pkgs.lib.optionalAttrs withCuda cudaEnv);

      # What ct2rs-sys needs to build CTranslate2 with CUDA.
      cudaEnv = {
        CUDA_TOOLKIT_ROOT_DIR = "${cuda.cudatoolkit}";
        CUDAToolkit_ROOT = "${cuda.cudatoolkit}";
        # sm_120 only (RTX 50xx): CMake reads CUDAARCHS; building every
        # architecture takes hours.
        CUDAARCHS = "120";
        # Plain g++ also compiles files that include cuda_runtime.h.
        CPATH = "${cuda.cudatoolkit}/include";
        # nvcc alone does not know where the CUDA headers and static libraries are.
        NVCC_APPEND_FLAGS = "-I${cuda.cudatoolkit}/include -L${cuda.cudatoolkit}/lib";
        CMAKE_INCLUDE_PATH = "${cuda.cudnn.include}/include";
        CMAKE_LIBRARY_PATH = "${cuda.cudnn.lib}/lib";
      };
      # cuDNN is linked, cuBLAS is loaded when needed (cargo feature `cuda`);
      # both and the driver (libcuda) are found through the rpath.
      cudaRustflags = builtins.concatStringsSep " " [
        "-L native=${cuda.cudnn.lib}/lib"
        "-C link-arg=-Wl,-rpath,${cuda.cudnn.lib}/lib"
        "-C link-arg=-Wl,-rpath,${cuda.libcublas.lib}/lib"
        "-C link-arg=-Wl,-rpath,/run/opengl-driver/lib"
      ];
    in
    {
      devShells = nixpkgs.lib.recursiveUpdate (forAllSystems (pkgs: {
        default = mkDevShell pkgs false;
      })) { ${cudaSystem}.cuda = mkDevShell cudaPkgs true; };

      packages = nixpkgs.lib.recursiveUpdate (forAllSystems (pkgs: {
        default = pkgs.callPackage ./default.nix { };
      })) {
        ${cudaSystem}.cuda = cudaPkgs.callPackage ./default.nix {
          # Built with the compiler CUDA supports.
          rustPlatform = cudaPkgs.makeRustPlatform {
            inherit (cudaPkgs) cargo rustc;
            stdenv = cuda.backendStdenv;
          };
          cudaSupport = true;
          cudaPackages = cuda;
          inherit cudaEnv cudaRustflags;
        };
      };

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
