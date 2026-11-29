# Homebrew tap formula for pleb (https://github.com/MeSH-Inc/pleb).
# Installs prebuilt Chromium 154 Cronet binary archives on macOS arm64 and Linux x86_64
# without requiring a Rust toolchain; falls back to pure-Rust reqwest source builds on
# platforms without a prebuilt archive (or --HEAD).
class Pleb < Formula
  desc "Local, zero-telemetry web acquisition and search CLI for AI agents"
  homepage "https://github.com/MeSH-Inc/pleb"
  version "0.5.1"
  license "MIT"
  head "https://github.com/MeSH-Inc/pleb.git", branch: "main"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/MeSH-Inc/pleb/releases/download/v0.5.1/pleb-v0.5.1-aarch64-apple-darwin.tar.gz"
      sha256 "5018b7fe8c12c1c296d840b3b5d08da6b0d9a68c2c5be8d8ae8b89ed60b3c35a"
    else
      url "https://github.com/MeSH-Inc/pleb/archive/refs/tags/v0.5.1.tar.gz"
      sha256 "28007061a18af73402ae24efd63c6ef2fdf570061b6230ea737327f47781b64f"
      depends_on "rust" => :build
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/MeSH-Inc/pleb/releases/download/v0.5.1/pleb-v0.5.1-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "d910b0c19a9346c5fff45aa34ec1dc801acd492d360cdc8fb77fbcf135ba462f"
    else
      url "https://github.com/MeSH-Inc/pleb/archive/refs/tags/v0.5.1.tar.gz"
      sha256 "28007061a18af73402ae24efd63c6ef2fdf570061b6230ea737327f47781b64f"
      depends_on "rust" => :build
    end
  end

  head do
    depends_on "rust" => :build
  end

  def prebuilt_cronet?
    !build.head? && ((OS.mac? && Hardware::CPU.arm?) || (OS.linux? && Hardware::CPU.intel?))
  end

  def install
    if prebuilt_cronet?
      if OS.linux?
        # Keep libcronet.so beside the real ELF binary in libexec so $ORIGIN resolves
        # without placing shared libraries in bin/.
        libexec.install "bin/pleb", "bin/libcronet.so"
        bin.install_symlink libexec/"pleb"
      else
        bin.install "bin/pleb"
      end
      pkgshare.install Dir["share/pleb/*"]
      prefix.install "THIRD_PARTY_NOTICES.md"
    else
      # Source fallback for platforms without a prebuilt Cronet archive (or --HEAD).
      system "cargo", "install", *std_cargo_args
      (pkgshare/"scripts").install "scripts/install-cef-mac.sh",
                                   "scripts/install-cef-linux.sh",
                                   "scripts/download-cronet-macos.sh",
                                   "scripts/download-cronet-linux.sh",
                                   "scripts/install-skill.sh"
      (pkgshare/"cef").install Dir["cef/*"]
      (pkgshare/"skills").install "skills/pleb"
      prefix.install "THIRD_PARTY_NOTICES.md" if File.exist?("THIRD_PARTY_NOTICES.md")
    end
  end

  def caveats
    cef_script = OS.mac? ? "install-cef-mac.sh" : "install-cef-linux.sh"
    if prebuilt_cronet?
      <<~EOS
        This formula installs prebuilt pleb with Chromium 154 Cronet TLS/HTTP2/QUIC support.
        To register `pleb mcp`, bundled SKILL.md, and Claude Code WebFetch hook, run:
          #{bin}/pleb setup
        Or install/refresh only the bundled agent skill:
          #{bin}/pleb skill install
        To install the optional CEF v6-meta renderer, run:
          bash #{pkgshare}/scripts/#{cef_script} --force
      EOS
    else
      <<~EOS
        This formula built pleb from source with the pure-Rust reqwest (rustls) transport.
        To register `pleb mcp`, bundled SKILL.md, and Claude Code WebFetch hook, run:
          #{bin}/pleb setup
        Or install/refresh only the bundled agent skill:
          #{bin}/pleb skill install
        To install the optional CEF v6-meta renderer, run:
          bash #{pkgshare}/scripts/#{cef_script} --force
      EOS
    end
  end

  test do
    assert_match "pleb #{version}", shell_output("#{bin}/pleb --version")
    assert_match "name: pleb", shell_output("#{bin}/pleb skill print")
    status = shell_output(
      "PLEB_HOME=#{testpath}/state PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1 #{bin}/pleb status --json",
    )
    assert_match "\"cronet_enabled\":true", status if prebuilt_cronet?
  end
end
