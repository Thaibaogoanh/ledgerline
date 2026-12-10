package dev.stockexchange.gateway.outbound;

import java.io.EOFException;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.channels.FileChannel;
import java.nio.file.Files;
import java.nio.file.NoSuchFileException;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.nio.file.StandardOpenOption;
import java.util.ArrayDeque;

/**
 * The few file operations the outbox needs. Production uses {@link #NIO}; the
 * power-loss test replaces it with a simulated disk that records every
 * operation and rebuilds what a power cut could have left behind.
 */
interface OutboxDisk {

    /** An open file. Writes are positional: there is no hidden file offset to get wrong. */
    interface File extends AutoCloseable {
        void write(ByteBuffer data, long position) throws IOException;

        void sync() throws IOException;

        @Override
        void close() throws IOException;
    }

    /** Creates missing directories, each one durable in its parent. */
    void createDirectories(Path dir) throws IOException;

    /** The whole file, or null if it does not exist. */
    byte[] read(Path file) throws IOException;

    /** Creates the file, or empties it if it exists. */
    File create(Path file) throws IOException;

    /** Atomically replaces {@code to}. Durable only after {@link #syncDirectory}. */
    void rename(Path from, Path to) throws IOException;

    void syncDirectory(Path dir) throws IOException;

    OutboxDisk NIO = new OutboxDisk() {
        private final boolean windows = System.getProperty("os.name").startsWith("Windows");

        @Override
        public void createDirectories(Path dir) throws IOException {
            ArrayDeque<Path> missing = new ArrayDeque<>();
            for (Path p = dir.toAbsolutePath(); p != null && !Files.exists(p); p = p.getParent()) {
                missing.push(p);
            }
            Files.createDirectories(dir);
            for (Path p : missing) {
                syncDirectory(p.getParent());
            }
        }

        @Override
        public byte[] read(Path file) throws IOException {
            try {
                return Files.readAllBytes(file);
            } catch (NoSuchFileException e) {
                return null;
            }
        }

        @Override
        public File create(Path file) throws IOException {
            FileChannel ch = FileChannel.open(file, StandardOpenOption.CREATE, StandardOpenOption.WRITE,
                    StandardOpenOption.TRUNCATE_EXISTING);
            return new File() {
                @Override
                public void write(ByteBuffer data, long position) throws IOException {
                    while (data.hasRemaining()) {
                        int n = ch.write(data, position);
                        if (n <= 0) {
                            throw new EOFException("write made no progress");
                        }
                        position += n;
                    }
                }

                @Override
                public void sync() throws IOException {
                    ch.force(true);
                }

                @Override
                public void close() throws IOException {
                    ch.close();
                }
            };
        }

        @Override
        public void rename(Path from, Path to) throws IOException {
            Files.move(from, to, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
        }

        /**
         * POSIX: a create or rename is durable only once the directory is
         * fsynced. Java cannot open a directory on Windows, where NTFS journals
         * the metadata itself; everywhere else a failure is a real failure.
         */
        @Override
        public void syncDirectory(Path dir) throws IOException {
            if (windows) {
                return;
            }
            try (FileChannel d = FileChannel.open(dir, StandardOpenOption.READ)) {
                d.force(true);
            }
        }
    };
}
