# FastEnhancer Base experimental

Esta rama añade un denoiser de escritorio opcional, FastEnhancer Base. Está
desactivado por defecto: los binarios, instaladores y paquetes de lanzamiento
nunca activan la feature `fastenhancer` ni incluyen pesos, y el servicio
nunca descarga un modelo ni una biblioteca de runtime. Todo lo siguiente es
solo para evaluación local.

## Pruébalo localmente

Compila el servicio con la feature (añade `--release` para medir el
rendimiento):

```sh
cargo build --locked -p litzd --features fastenhancer
```

Compila también la app del teléfono desde la misma rama (ver *Compilación*
en el README). Las versiones antiguas de la app no entienden la opción
`fast_enhancer_base`, así que usa versiones experimentales correspondientes
en el teléfono y el ordenador. El protocolo v2 no cambia.

Proporciona un ONNX Runtime CPU de confianza 1.24 o posterior y los archivos
del modelo:

```sh
packaging/fetch-model.sh DIR                # DeepFilterNet, para que siga funcionando
packaging/fetch-fastenhancer-models.sh DIR  # Pesos de FastEnhancer Base, SHA-256 fijado
export LITZ_DATA_DIR=$PWD/DIR
export ORT_DYLIB_PATH=/ruta/absoluta/a/libonnxruntime.so  # .dll en Windows
```

Verifica la descarga de ONNX Runtime con la suma de verificación del
proveedor. El CI prueba la 1.32.0 fijada para Linux/Windows x86_64; ver
`packaging/onnxruntime-ci-requirements.txt`.

`ORT_DYLIB_PATH` debe estar en el entorno del proceso `litzd`. La app ofrece
Base solo cuando el servicio se compiló con la feature y están presentes
tanto la biblioteca de runtime como `base.onnx`. En NixOS,
`pkgs.onnxruntime` proporciona esa biblioteca.

## Comportamiento y auditoría

El adaptador añade 1.024 muestras (21,33 ms a 48 kHz) de latencia, sin contar
el limitador, la puerta y el transporte existentes. FastEnhancer no tiene
salida de actividad de voz, así que el pipeline ejecuta su detector RNNoise
sobre el audio ya denoised y retardado. RNNoise y DeepFilterNet siguen
disponibles.

```sh
LITZ_TEST_FASTENHANCER=1 cargo test --locked -p litzd --features fastenhancer fastenhancer
cargo test --release --locked -p litzd --features fastenhancer speech_quality_matrix -- --ignored --nocapture
```

La auditoría escribe los WAV y `report.json` en `target/audio-audit`
(o `LITZ_AUDIT_DIR`).

Los pesos proceden de checkpoints públicos de FastEnhancer; su licencia de
redistribución **no está aclarada**. Consulta la [procedencia en los avisos
de terceros](../THIRD_PARTY_NOTICES).
