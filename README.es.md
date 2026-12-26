<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/banner-dark.svg">
  <img alt="Litz Audio" src="docs/images/banner-light.svg" width="100%">
</picture>

[English](README.md) | Español

Litz convierte tu teléfono Android en un micrófono para tu PC con Linux o Windows, y te deja escuchar en los dos sentidos: el sonido de la computadora en el teléfono, o el del teléfono en la computadora, incluidas las llamadas. Todo va por tu red local, o por cable USB si lo prefieres.

En la computadora corre un servicio pequeño en segundo plano llamado `litzd`. La app del teléfono lo encuentra y se conecta.

<table align="center">
  <tr>
    <th>Inicio</th>
    <th>Escuchar el teléfono</th>
    <th>Ajustes</th>
  </tr>
  <tr>
    <td><img src="fastlane/metadata/android/es-ES/images/phoneScreenshots/home.png" width="260" alt="Pantalla de inicio con el micrófono activado y la computadora sonando en el teléfono"></td>
    <td><img src="fastlane/metadata/android/es-ES/images/phoneScreenshots/listen-phone.png" width="260" alt="Escuchar en Teléfono, con la salida de la computadora y la opción de silenciar el teléfono"></td>
    <td><img src="fastlane/metadata/android/es-ES/images/phoneScreenshots/settings.png" width="260" alt="Ajustes con supresión de ruido RNNoise y procesamiento de voz"></td>
  </tr>
</table>

<p align="center">
  <img src="docs/images/notification.png" width="520" alt="El reproductor de la computadora en las notificaciones del teléfono, con anterior, pausa, siguiente, silenciar y detener"><br>
  <sub>Mientras escuchas la computadora, su reproductor aparece en las notificaciones del teléfono.</sub>
</p>

Litz todavía es joven y seguramente te vas a topar con errores, sobre todo en Windows. Si pasa, [abre un issue](https://github.com/ArturoAtomplay/litz-audio/issues) (en español está bien).

## Instalación

### Linux

Necesitas PipeWire 1.0 o más reciente, o PulseAudio.

```sh
curl -fsSL https://github.com/ArturoAtomplay/litz-audio/releases/latest/download/install.sh | sh
```

El script instala Litz en `~/.local` y lo arranca cuando inicias sesión. No necesita root.

Si prefieres un paquete, hay `.deb` y `.rpm` en la [página de releases](https://github.com/ArturoAtomplay/litz-audio/releases). Después de instalarlo, arranca el servicio una vez:

```sh
systemctl --user enable --now litzd
```

En NixOS, el flake de este repo trae un módulo: `services.litz-audio.enable = true`.

### Windows

Ejecuta el instalador de la [página de releases](https://github.com/ArturoAtomplay/litz-audio/releases). Para usar el teléfono como micrófono también necesitas [VB-CABLE](https://vb-audio.com/Cable/). Escuchar funciona sin él, en cualquier sentido.

### Android

Instala el APK de la [página de releases](https://github.com/ArturoAtomplay/litz-audio/releases). Escuchar el teléfono necesita Android 13 o posterior; todo lo demás funciona desde Android 6.

## Uso

1. Conecta el teléfono y la computadora a la misma red.
2. Abre Litz en el teléfono y toca tu computadora.
3. En la computadora, haz clic en Allow.

Mientras se vinculan, las dos pantallas muestran el mismo código de seis dígitos. Acepta solo si coinciden. Después de la primera vez, el teléfono se reconecta solo.

En Discord, Zoom o lo que uses para llamadas, elige **Litz Microphone** (Linux) o **CABLE Output** (Windows) como micrófono.

Si el teléfono no ve la computadora, prueba con **Vincular por dirección IP** y revisa que el firewall deje pasar el puerto UDP 47165 y mDNS (UDP 5353). El anclaje USB también funciona. Hay más ayuda en la [guía de solución de problemas](docs/troubleshooting.es.md).

Con el micrófono activado, la PC también oye lo que suene por el altavoz del teléfono. Con audífonos no pasa. Sin ellos, el modo de grabación **Llamadas y reuniones** en Ajustes usa la cancelación de eco del teléfono si la tiene, y Android trata tu voz como en una llamada.

Para ver o quitar teléfonos vinculados desde la computadora, usa `litzd devices` o `litzd forget NOMBRE` (`litzd forget --all` quita todos).

No hay una ventana de Litz en la computadora, ni en Linux ni en Windows. `litzd` corre en segundo plano y lo único que aparece ahí es el aviso de vinculación del paso 3. Todo lo que usas cada día —el micrófono, Escuchar, las salidas, el silencio y los ajustes de audio— está en la app del teléfono, así que los controles son los mismos en cualquier sistema.

### Escuchar

Activa **Escuchar** y elige en qué sentido.

- **Computadora**: el teléfono reproduce lo que suena en la computadora, desde la salida que elijas. El reproductor de la computadora, sea Spotify, un navegador o cualquier otro con controles multimedia, aparece en las notificaciones del teléfono, así que puedes pausar o cambiar de canción desde ahí. **Silenciar la computadora al escuchar** deja sonando solo el teléfono; Litz le quita el silencio a la computadora al terminar.
- **Teléfono**: la computadora reproduce todo lo que suena en el teléfono, incluidas las llamadas, en la salida que elijas. Las alarmas, los tonos y las notificaciones se quedan en el teléfono. **Silenciar el teléfono al escuchar** deja sonando solo la computadora.

Litz captura el sonido del teléfono con la depuración inalámbrica del propio teléfono, así que necesita una configuración que se hace una sola vez, sin computadora ni cable:

1. Activa las opciones de desarrollador: en Información del teléfono, toca siete veces Número de compilación.
2. En Litz, elige **Teléfono** en Escuchar y toca **Vincular**. Litz abre las opciones de desarrollador y muestra una notificación.
3. Activa la **Depuración inalámbrica**, toca **Vincular dispositivo con un código** y escribe el código en la notificación de Litz.

A partir de ahí, Litz enciende la depuración inalámbrica mientras escuchas el teléfono y la deja como estaba al terminar. Para deshacer la configuración, quita a Litz de los dispositivos vinculados en Depuración inalámbrica.

## Compilar

Necesitas Rust (la versión está fijada en `rust-toolchain.toml`). En Linux también hacen falta los headers de PipeWire y PulseAudio, `pkg-config` y `libclang`. Con Nix, `nix develop` te da todo.

```sh
packaging/fetch-model.sh target/model    # modelo de DeepFilterNet, para los tests
export LITZ_DATA_DIR=$PWD/target/model   # nix develop lo configura por ti
cargo build --release -p litzd
cargo test -p litz-core -p litzd
```

La app de Android está en `android/`. Necesita JDK 17, el SDK y el NDK de Android, y `cargo-ndk`. `nix develop .#android` los configura.

```sh
android/gradlew -p android :app:assembleFossDebug   # sin anuncios ni librerías propietarias
android/gradlew -p android :app:assemblePlayDebug   # versión de Google Play, con anuncios de prueba de Google
```

## Apoyo

Hago Litz en mi tiempo libre. Si te sirve, puedes invitarme un café en [Ko-fi](https://ko-fi.com/arturoatomplay). Lo que llega se va en teléfonos para probar. Reportar errores o contarme cómo funciona en tu dispositivo ayuda igual.

## Licencia

GPL-3.0-or-later, con un permiso adicional para enlazar el SDK de Google Mobile Ads en la versión de Google Play. Ver [LICENSE](LICENSE), [LICENSE-EXCEPTION](LICENSE-EXCEPTION) y [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES).

También: [política de privacidad](PRIVACY.md), [reportar una vulnerabilidad](SECURITY.md), [cómo contribuir](CONTRIBUTING.md) (en inglés).

### Supresión de ruido FastEnhancer opcional

Compila el servicio con `cargo build --locked -p litzd --features fastenhancer`.
Instala la biblioteca CPU ONNX Runtime 1.24+ y configura `ORT_DYLIB_PATH` con
su ruta absoluta. Ejecuta `packaging/fetch-fastenhancer-models.sh DIR` y
configura `LITZ_DATA_DIR=DIR` antes de iniciar el servicio. La aplicación ofrece
Nano, Base y Small (el modelo Mini actual, idéntico a Small v1.2.0) si están
presentes. Verifica los hashes al inicializar: si falla un modelo guardado,
el micrófono continúa sin efectos e intenta recuperarlos automáticamente.
Una selección explícita que no se pueda inicializar se rechaza. No descarga
modelos ni bibliotecas al ejecutarse; RNNoise y
DeepFilterNet se mantienen. FastEnhancer es opcional, no incluido en las
compilaciones estándar. Añade 1.024 muestras (21,33 ms); con el limitador
son 26,33 ms y con la puerta de entrada habilitada son 46,33 ms, sin incluir
la latencia del transporte ni del dispositivo.
Actualiza ambos dispositivos juntos: se usa el protocolo v3.
