import java.net.URI;
import java.nio.file.*;
import java.nio.file.attribute.BasicFileAttributes;
import java.security.MessageDigest;
import java.security.SecureRandom;
import java.util.*;
import org.cryptomator.cryptofs.*;
import org.cryptomator.cryptolib.api.*;
import org.cryptomator.cryptolib.common.MasterkeyFileAccess;

/** Makes and reads vaults with the library that Cryptomator itself uses. */
public class Vault {
    static final URI KEY = URI.create("masterkeyfile:masterkey.cryptomator");
    static final SecureRandom RANDOM = new SecureRandom();

    public static void main(String[] args) throws Exception {
        Path vault = Path.of(args[1]);
        String password = args[2];
        switch (args[0]) {
            case "make" -> make(vault, password, CryptorProvider.Scheme.valueOf(args[3]));
            case "show" -> {
                try (FileSystem files = open(vault, password)) {
                    show(files.getPath("/"));
                }
            }
            case "change" -> {
                try (FileSystem files = open(vault, password)) {
                    fill(files.getPath("/from cryptomator"));
                }
            }
            default -> throw new IllegalArgumentException(args[0]);
        }
    }

    static MasterkeyLoader loader(Path vault, String password) {
        var access = new MasterkeyFileAccess(new byte[0], RANDOM);
        return id -> access.load(vault.resolve("masterkey.cryptomator"), password);
    }

    static FileSystem open(Path vault, String password) throws Exception {
        var properties = CryptoFileSystemProperties.cryptoFileSystemProperties()
                .withKeyLoader(loader(vault, password)).build();
        return CryptoFileSystemProvider.newFileSystem(vault, properties);
    }

    static void make(Path vault, String password, CryptorProvider.Scheme scheme) throws Exception {
        Files.createDirectories(vault);
        var access = new MasterkeyFileAccess(new byte[0], RANDOM);
        try (Masterkey key = Masterkey.generate(RANDOM)) {
            access.persist(key, vault.resolve("masterkey.cryptomator"), password);
        }
        var properties = CryptoFileSystemProperties.cryptoFileSystemProperties()
                .withKeyLoader(loader(vault, password)).withCipherCombo(scheme).build();
        CryptoFileSystemProvider.initialize(vault, properties, KEY);
        try (FileSystem files = open(vault, password)) {
            fill(files.getPath("/"));
        }
    }

    /** What is in here is also in crates/starport-core/tests/vaults.rs. */
    static void fill(Path root) throws Exception {
        Files.createDirectories(root);
        Files.writeString(root.resolve("hello.txt"), "Hello from Cryptomator\n");
        Files.createFile(root.resolve("empty"));
        Path folder = Files.createDirectories(root.resolve("folder/inner"));
        Files.writeString(folder.resolve("Grüße 🦀.txt"), "ü");
        // One chunk exactly, one more byte, and several.
        for (int size : new int[] {32768, 32769, 100000}) {
            Files.write(root.resolve("folder/" + size + ".bin"), pattern(size));
        }
        Files.writeString(root.resolve("n".repeat(200) + ".txt"), "long");
        Files.createDirectory(root.resolve("d".repeat(180)));
        Files.writeString(root.resolve("d".repeat(180)).resolve("in a long folder"), "deep");
        Files.createSymbolicLink(root.resolve("link"), root.getFileSystem().getPath("folder/inner"));
    }

    static byte[] pattern(int size) {
        byte[] data = new byte[size];
        for (int at = 0; at < size; at++) data[at] = (byte) (at % 251);
        return data;
    }

    /** One line for each thing in there: kind, name and what it contains. */
    static void show(Path root) throws Exception {
        var lines = new TreeSet<String>();
        Files.walkFileTree(root, new SimpleFileVisitor<>() {
            @Override
            public FileVisitResult preVisitDirectory(Path folder, BasicFileAttributes attributes) {
                lines.add("folder " + folder);
                return FileVisitResult.CONTINUE;
            }

            @Override
            public FileVisitResult visitFile(Path file, BasicFileAttributes attributes) throws java.io.IOException {
                if (attributes.isSymbolicLink()) {
                    lines.add("link " + file + " -> " + Files.readSymbolicLink(file));
                    return FileVisitResult.CONTINUE;
                }
                try {
                    byte[] data = Files.readAllBytes(file);
                    if (data.length != attributes.size()) throw new java.io.IOException("wrong size of " + file);
                    byte[] hash = MessageDigest.getInstance("SHA-256").digest(data);
                    lines.add("file " + file + " " + data.length + " " + HexFormat.of().formatHex(hash));
                } catch (java.security.NoSuchAlgorithmException e) {
                    throw new AssertionError(e);
                }
                return FileVisitResult.CONTINUE;
            }
        });
        lines.forEach(line -> System.out.println("| " + line));
    }
}
