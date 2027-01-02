class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.5.0/floe-macos-aarch64"
      sha256 "237f81254dc279b7dcc06f364f9259f93e96f08414604a2edd68604d6b0a96b1"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.5.0/floe-macos-x86_64"
      sha256 "c529bba7c2efbcbb9f760a97e7d754227edfd81ff25a6b492bc17d4a9045f81f"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.5.0/floe-linux-x86_64"
      sha256 "122ebdc5a095106b4a60db5b79ad165b63c3c6105de3c4f1b0615e5f36a6da14"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.5.0/floe-linux-aarch64"
      sha256 "4f9e2bbfb0c74823bcc527dcfb6c768840360687b6de5feb9926bfa5ce62b5d2"
    end
  end

  def install
    binary = if OS.mac?
      Hardware::CPU.arm? ? "floe-macos-aarch64" : "floe-macos-x86_64"
    else
      Hardware::CPU.arm? ? "floe-linux-aarch64" : "floe-linux-x86_64"
    end
    bin.install binary => "floe"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/floe --version")
  end
end
