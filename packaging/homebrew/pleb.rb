# Homebrew tap formula for pleb (https://github.com/MeSH-Inc/pleb).
# Installs prebuilt Chromium 154 Cronet binary archives on macOS arm64 and Linux x86_64
# without requiring a Rust toolchain; falls back to pure-Rust reqwest source builds on
# platforms without a prebuilt archive (or --HEAD).
class Pleb < Formula
  desc "Local, zero-telemetry web acquisition and search CLI for AI agents"
  homepage "https://github.com/MeSH-Inc/pleb"
  version "0.7.1"
  license "MIT"
  head "https://github.com/MeSH-Inc/pleb.git", branch: "main"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/MeSH-Inc/pleb/releases/download/v0.7.1/pleb-v0.7.1-aarch64-apple-darwin.tar.gz"
      sha256 "e15ddf68aaa1e8b275e3c385693a906d49267f543365b366ab90633d82314e87"
    else
      url "https://github.com/MeSH-Inc/pleb/archive/refs/tags/v0.7.1.tar.gz"
      sha256 "4d2a97d2c6687ab7d4c3329461a166904b96fc2914f9666b6c758226d8bc2a0c"
      depends_on "rust" => :build
    end
  end

  on_linux do
    if Hardware::CPU.intel?
      url "https://github.com/MeSH-Inc/pleb/releases/download/v0.7.1/pleb-v0.7.1-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "6140ff26684936151553945a11de7f82a891cf5b425bec243b53a3f287af4dd7"
    else
      url "https://github.com/MeSH-Inc/pleb/archive/refs/tags/v0.7.1.tar.gz"
      sha256 "4d2a97d2c6687ab7d4c3329461a166904b96fc2914f9666b6c758226d8bc2a0c"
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
                                   "scripts/install-skill.sh",
                                   "scripts/generate-reveal-header.py"
      (pkgshare/"cef").install Dir["cef/*"]
      (pkgshare/"skills").install "skills/pleb"
      prefix.install "THIRD_PARTY_NOTICES.md" if File.exist?("THIRD_PARTY_NOTICES.md")
    end
  end

  def caveats
    transport = if prebuilt_cronet?
      "This formula installs prebuilt pleb with Chromium 154 Cronet TLS/HTTP2/QUIC support."
    else
      "This formula built pleb from source with the pure-Rust reqwest (rustls) transport."
    end
    cef_script = if OS.mac? && Hardware::CPU.arm?
      "install-cef-mac.sh"
    elsif OS.linux?
      "install-cef-linux.sh"
    end
    renderer = if cef_script
      "To install the optional CEF v6-meta renderer, run:\n  bash #{pkgshare}/scripts/#{cef_script} --force"
    else
      "CEF requires Apple Silicon macOS or Linux. Use --cdp-url for browser rendering on Intel macOS."
    end
    <<~EOS
      #{transport}
      To register `pleb mcp`, bundled SKILL.md, and Claude Code WebFetch hook, run:
        #{bin}/pleb setup
      Or install/refresh only the bundled agent skill:
        #{bin}/pleb skill install
      #{renderer}
    EOS
  end

  test do
    assert_match "pleb #{version}", shell_output("#{bin}/pleb --version")
    assert_match "name: pleb", shell_output("#{bin}/pleb skill print")
    schema = shell_output("PLEB_HOME=#{testpath}/no-such-dir/state PLEB_NO_HOME_CEF=1 " \
                          "PLEB_NO_KEYCHAIN=1 #{bin}/pleb schema fetch")
    assert_match '"mcp_structured"', schema
    status = shell_output(
      "PLEB_HOME=#{testpath}/state PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1 #{bin}/pleb status --json",
    )
    assert_match "\"cronet_enabled\":true", status if prebuilt_cronet?
  end
end
