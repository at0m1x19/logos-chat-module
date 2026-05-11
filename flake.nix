{
  description = "Logos Chat Module";

  inputs = {
    # DEBUG: pin logos-cpp-sdk to the rev the daemon (logos-logoscore-cli @ 5a1cf74)
    # is linked against, so the plugin's QRO ABI matches the daemon's.
    # Without this, chat-module's plugin links against logos-cpp-sdk 1468180b2567
    # (via logos-module-builder), while the daemon links 25c88f4d48fa — 5 SDK
    # commits apart, two of which touch cpp/implementations/qt_remote/remote_transport.cpp
    # and cpp/logos_api_consumer.cpp (the QRO transport layer suspected in the
    # initChat hang).
    logos-cpp-sdk.url = "github:logos-co/logos-cpp-sdk/25c88f4d48fa95ea4437194bcf60bd8d0cf84a74";
    logos-module-builder = {
      url = "github:logos-co/logos-module-builder";
      inputs.logos-cpp-sdk.follows = "logos-cpp-sdk";
    };
    nix-bundle-lgx.url = "github:logos-co/nix-bundle-lgx";
    logos-chat.url = "git+https://github.com/logos-messaging/logos-chat?submodules=1&rev=53302e4373755b72391727de3d5d2b30e1239dbb";
  };

  outputs = inputs@{ logos-module-builder, ... }:
    logos-module-builder.lib.mkLogosModule {
      src = ./.;
      configFile = ./metadata.json;
      flakeInputs = inputs;
      externalLibInputs = {
        chat = inputs.logos-chat;
      };
      # TODO: The module builder copies the wrong header from the flake output.
      # liblogoschat.h lives in the source tree, not the build output.
      # Should be fixed in logos-module-builder (e.g. header_path in metadata.json).
      preConfigure = ''
        mkdir -p lib
        for f in $(find /nix/store -maxdepth 5 -name "liblogoschat.h" 2>/dev/null); do
          cp "$f" lib/ 2>/dev/null || true
        done
      '';
      tests = {
        dir = ./tests;
        mockCLibs = [ "logoschat" ];
      };
    };
}
