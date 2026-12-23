class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.2/floe-macos-aarch64"
      sha256 "0573e8e389f599aab7d24eab60838419be7c1cd9d288cbb2cdc3dc57c2be18ef"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.2/floe-macos-x86_64"
      sha256 "dcd2ce101394b9d8e9e7695f49baaf28b5c2ce97ec812c3dd5d2d6ab6f19d09e"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.2/floe-linux-x86_64"
      sha256 "0361b1e66ad28ef641f08d1b6b1f3182dc34b33d7a6c7eee8534da3dc7e820fc"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.2/floe-linux-aarch64"
      sha256 "9ca38a6fdb13ef58053f013865e176fc4f9322692d0bb3e63d5ba8cae4d7cf6e"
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
