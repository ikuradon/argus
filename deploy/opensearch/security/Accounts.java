// The accounts of OpenSearch (docs/operations.md §11), run by accounts.sh in the OpenSearch image, as root, on the
// directory of the secrets. Passwords are made here and go to files only, each readable by the one service that needs it.
//   prepare        make what is missing, offline: passwords, internal_users.yml, config.yml, Dashboards' secrets
//   apply          send users, roles, mappings and the login to a running OpenSearch
//   rotate NAME    a new password for one account, in OpenSearch and in its file; then restart its service
import java.io.IOException;
import java.math.BigInteger;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.PosixFilePermissions;
import java.security.KeyFactory;
import java.security.SecureRandom;
import java.security.spec.RSAPublicKeySpec;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Base64;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.stream.Collectors;
import org.opensearch.security.tools.Hasher;
import org.snakeyaml.engine.v2.api.Load;
import org.snakeyaml.engine.v2.api.LoadSettings;

public class Accounts {
  static final Path OUT = Path.of("/secrets");
  static final Path IN = Path.of("/usr/share/opensearch/accounts");
  static final String API = System.getenv().getOrDefault("ARGUS_OPENSEARCH_URL", "http://opensearch:9200") + "/_plugins/_security/api/";

  /** Account, the uid that reads its file, and the shape of the file. */
  record Account(String name, int uid, String file, String shape) {}

  static final String LINE = "%s:%s\n", CURL = "user = \"%s:%s\"\n";
  static final List<Account> ACCOUNTS = List.of(
      new Account("argus-ingest", 23101, "ingest", LINE),
      new Account("argus-serve", 23102, "serve", LINE),
      new Account("argus-scorer", 23101, "scorer", LINE),
      new Account("argus-monitor", 1000, "monitor.curlrc", CURL),
      new Account("argus-admin", 1000, "admin.curlrc", CURL),
      new Account("argus-dashboards", 0, "dashboards", LINE),
      new Account("argus-emergency", 0, "emergency", LINE));

  public static void main(String[] args) throws Exception {
    // The whole login before anything is written or sent: a half one changes nothing.
    filled("config.yml");
    filled("roles_mapping.yml");
    clientSecret();
    switch (String.join(" ", args)) {
      case "prepare" -> prepare();
      case "apply" -> apply();
      default -> {
        if (args.length != 2 || !args[0].equals("rotate")) fail("usage: prepare | apply | rotate NAME");
        rotate(ACCOUNTS.stream().filter(a -> a.name.equals("argus-" + args[1])).findFirst().orElse(null));
      }
    }
  }

  static void prepare() throws Exception {
    var users = new StringBuilder("_meta:\n  type: internalusers\n  config_version: 2\n");
    for (Account account : ACCOUNTS) {
      if (missing(account.file)) save(account, random());
      users.append("%s: { reserved: true, hash: '%s' }\n".formatted(account.name, hash(password(account))));
    }
    write("internal_users.yml", 1000, users.toString());
    write("roles_mapping.yml", 1000, filled("roles_mapping.yml"));
    write("config.yml", 1000, filled("config.yml"));
    dashboards();
    System.out.println(login().isEmpty() ? "prepared, without a login provider" : "prepared");
  }

  static void apply() throws Exception {
    String admin = password(ACCOUNTS.stream().filter(a -> a.name.equals("argus-admin")).findFirst().get());
    prepare();
    send(admin, "internalusers", yaml(Files.readString(OUT.resolve("internal_users.yml"))));
    send(admin, "roles", yaml(Files.readString(Path.of("/usr/share/opensearch/config/opensearch-security/roles.yml"))));
    send(admin, "rolesmapping", yaml(Files.readString(OUT.resolve("roles_mapping.yml"))));
    put(admin, "securityconfig/config", yaml(Files.readString(OUT.resolve("config.yml"))).get("config"));
    System.out.println("applied");
  }

  static void rotate(Account account) throws Exception {
    if (account == null) fail("no such account");
    String admin = password(ACCOUNTS.stream().filter(a -> a.name.equals("argus-admin")).findFirst().get());
    String fresh = random();
    put(admin, "internalusers/" + account.name, Map.of("hash", hash(fresh), "reserved", true));
    save(account, fresh);
    // Said before anything else can fail: from here on the old password is refused.
    System.out.println("rotated " + account.name + ": restart what uses it");
    dashboards();
    prepare();
  }

  // --- The login provider ---

  /** Issuer, client and group: all three, or none (then nobody logs in to Dashboards). */
  static Map<String, String> login() throws IOException {
    var login = new LinkedHashMap<String, String>();
    for (String name : List.of("ISSUER", "CLIENT", "GROUP")) {
      String value = System.getenv().getOrDefault("LOGIN_" + name, "");
      if (!value.isEmpty()) login.put(name, value);
    }
    if (login.isEmpty()) return login;
    if (login.size() < 3)
      fail("set all of ARGUS_DASHBOARDS_OIDC_ISSUER, _OIDC_CLIENT_ID and _ALLOWED_GROUP, or none");
    if (!login.values().stream().allMatch(v -> v.matches("[A-Za-z0-9._:/-]+"))) fail("a value of the login has a character that is not allowed");
    if (!login.get("GROUP").matches("[A-Za-z0-9._-]+") || login.get("GROUP").startsWith("argus-"))
      fail("ARGUS_DASHBOARDS_ALLOWED_GROUP must be one name of letters, digits, . _ - and not begin with argus-");
    return login;
  }

  static String filled(String file) throws Exception {
    String text = Files.readString(IN.resolve(file));
    var login = login();
    if (login.isEmpty()) {
      // Without a provider: no such domain, and no group that means anything.
      return text.replaceAll("(?m)^ +# The ID token that(?s:.*)", "").replace(", backend_roles: ['@GROUP@']", "");
    }
    return text.replace("'@KEYS@'", keys()).replace("@ISSUER@", login.get("ISSUER")).replace("@CLIENT@", login.get("CLIENT")).replace("@GROUP@", login.get("GROUP"));
  }

  /** The RSA keys of jwks.json (what the provider publishes) as the plugin wants them. */
  static String keys() throws Exception {
    Path file = OUT.resolve("jwks.json");
    if (!Files.exists(file)) fail("jwks.json is missing: the keys that the provider publishes");
    var keys = new ArrayList<String>();
    for (Object entry : (List<?>) yaml(Files.readString(file)).get("keys")) {
      Map<?, ?> key = (Map<?, ?>) entry;
      if (!"RSA".equals(key.get("kty")) || "enc".equals(key.get("use"))) continue;
      var spec = new RSAPublicKeySpec(number(key.get("n")), number(key.get("e")));
      if (spec.getModulus().bitLength() < 2048) fail("jwks.json: a key below 2048 bits");
      keys.add("'" + Base64.getEncoder().encodeToString(KeyFactory.getInstance("RSA").generatePublic(spec).getEncoded()) + "'");
    }
    if (keys.isEmpty()) fail("jwks.json holds no RSA key");
    return String.join(", ", keys);
  }

  static BigInteger number(Object value) {
    return new BigInteger(1, Base64.getUrlDecoder().decode((String) value));
  }

  /** The secret of the client, which a login needs; without a login none is passed on. */
  static String clientSecret() throws IOException {
    if (login().isEmpty()) return "";
    if (missing("client-secret")) fail("client-secret is missing or empty");
    String client = Files.readString(OUT.resolve("client-secret")).strip();
    if (!client.matches("[!-&(-~]+")) fail("client-secret is empty or holds a character that is not allowed");
    return client;
  }

  /** What Dashboards must not have in its environment, as a second configuration file. */
  static void dashboards() throws Exception {
    if (missing("cookie-password")) write("cookie-password", 0, random());
    String text = "opensearch.password: '%s'\nopensearch_security.cookie.password: '%s'\n".formatted(
        password(ACCOUNTS.stream().filter(a -> a.name.equals("argus-dashboards")).findFirst().get()), Files.readString(OUT.resolve("cookie-password")).strip());
    write("dashboards-emergency.yml", 1000, text);
    String client = clientSecret();
    if (!client.isEmpty()) text += "opensearch_security.openid.client_secret: '%s'\n".formatted(client);
    write("dashboards.yml", 1000, text);
  }

  // --- Files ---

  /** Also a file that was made and never filled. */
  static boolean missing(String name) throws IOException {
    Path path = OUT.resolve(name);
    return !Files.exists(path) || Files.size(path) == 0;
  }

  static String password(Account account) throws IOException {
    String text = Files.readString(OUT.resolve(account.file));
    if (!text.contains(account.name + ":")) fail(account.file + " does not hold the password of " + account.name + ": delete it");
    return text.substring(text.indexOf(account.name + ":") + account.name.length() + 1).replaceAll("[\"\\s]+$", "");
  }

  static void save(Account account, String password) throws IOException {
    write(account.file, account.uid, account.shape.formatted(account.name, password));
  }

  /** In place: a service that has the file mounted sees the same file. */
  static void write(String name, int uid, String text) throws IOException {
    Path path = OUT.resolve(name);
    if (!Files.exists(path)) Files.createFile(path, PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rw-------")));
    Files.writeString(path, text);
    Files.setAttribute(path, "unix:uid", uid);
    Files.setAttribute(path, "unix:gid", uid);
    Files.setPosixFilePermissions(path, PosixFilePermissions.fromString("r--------"));
  }

  static String random() {
    byte[] bytes = new byte[32];
    new SecureRandom().nextBytes(bytes);
    return Base64.getUrlEncoder().withoutPadding().encodeToString(bytes);
  }

  /** The passwords are 256 random bits: nothing is gained by a slow hash, and OpenSearch computes it again every hour. */
  static String hash(String password) {
    return Hasher.hash(password.toCharArray(), org.opensearch.common.settings.Settings.builder()
        .put("plugins.security.password.hashing.algorithm", "bcrypt").put("plugins.security.password.hashing.bcrypt.rounds", 4).build());
  }

  // --- The REST API ---

  static void send(String admin, String kind, Map<String, Object> entries) throws Exception {
    // OpenSearch takes no change of the role that administers the plugin: it stays as it was at the first start.
    for (var entry : entries.entrySet())
      if (!List.of("_meta", "argus_admin").contains(entry.getKey())) put(admin, kind + "/" + entry.getKey(), entry.getValue());
  }

  static void put(String admin, String path, Object body) throws Exception {
    var request = HttpRequest.newBuilder(URI.create(API + path)).timeout(Duration.ofSeconds(30))
        .header("content-type", "application/json")
        .header("authorization", "Basic " + Base64.getEncoder().encodeToString(("argus-admin:" + admin).getBytes()))
        .PUT(HttpRequest.BodyPublishers.ofString(json(body))).build();
    var answer = HttpClient.newHttpClient().send(request, HttpResponse.BodyHandlers.ofString());
    if (answer.statusCode() / 100 != 2) fail(path + ": " + answer.statusCode() + " " + answer.body());
  }

  @SuppressWarnings("unchecked")
  static Map<String, Object> yaml(String text) {
    return (Map<String, Object>) new Load(LoadSettings.builder().build()).loadFromString(text);
  }

  static String json(Object value) {
    return switch (value) {
      case Map<?, ?> map -> map.entrySet().stream().map(e -> json(e.getKey()) + ":" + json(e.getValue())).collect(Collectors.joining(",", "{", "}"));
      case List<?> list -> list.stream().map(Accounts::json).collect(Collectors.joining(",", "[", "]"));
      case String text -> "\"" + text.replace("\\", "\\\\").replace("\"", "\\\"").replace("\n", "\\n") + "\"";
      default -> String.valueOf(value);
    };
  }

  static void fail(String reason) {
    System.err.println("not done: " + reason);
    System.exit(1);
  }
}
