#!/usr/bin/env sh
set -eu

MAVEN_VERSION=3.9.11
BASE_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
MAVEN_HOME="$BASE_DIR/.mvn/apache-maven-$MAVEN_VERSION"
MAVEN_CMD="$MAVEN_HOME/bin/mvn"

if [ ! -x "$MAVEN_CMD" ]; then
  echo "Maven $MAVEN_VERSION not found; downloading the local wrapper distribution..."
  mkdir -p "$BASE_DIR/.mvn"
  ZIP="$BASE_DIR/.mvn/apache-maven-$MAVEN_VERSION-bin.zip"
  URL="https://archive.apache.org/dist/maven/maven-3/3.9.11/binaries/apache-maven-3.9.11-bin.zip"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$URL" -o "$ZIP"
  else
    wget -q "$URL" -O "$ZIP"
  fi
  unzip -q "$ZIP" -d "$BASE_DIR/.mvn"
  rm "$ZIP"
fi

exec "$MAVEN_CMD" "$@"
