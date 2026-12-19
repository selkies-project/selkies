# The OSS-Fuzz builder for the selkies-rtc, selkies-usb, selkies-device-link, pixelflux, and pcmflux fuzz workspaces.
FROM gcr.io/oss-fuzz-base/base-builder-rust
COPY . $SRC/selkies
COPY .clusterfuzzlite/build.sh $SRC/
WORKDIR $SRC/selkies
