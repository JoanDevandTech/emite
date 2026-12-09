//! Redes neuronales con Windows ML, el motor ONNX que trae Windows (10 y 11):
//! sin bibliotecas que distribuir. Corre en la GPU con DirectML o, si no se
//! puede, en la CPU. Hay que usarlo desde un hilo con WinRT iniciado.
//!
//! Adaptado del port a Windows de DesiList753
//! (<https://github.com/DesiList753/midulive>, `crates/platform-windows/src/ml.rs`).

use windows::AI::MachineLearning::{
    ILearningModelFeatureDescriptor, LearningModel, LearningModelBinding, LearningModelDevice, LearningModelDeviceKind,
    LearningModelFeatureKind, LearningModelSession, TensorFeatureDescriptor, TensorFloat,
};
use windows::Foundation::IMemoryBuffer;
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference};
use windows::Win32::System::WinRT::IMemoryBufferByteAccess;
use windows::core::{HSTRING, Interface};
use windows_collections::IVectorView;
use windows_future::IAsyncOperation;

/// Un modelo de una entrada y una salida, ambas tensores de `f32`.
pub struct Model {
    session: LearningModelSession,
    input: HSTRING,
    output: HSTRING,
    input_shape: Vec<i64>,
    on_gpu: bool,
}

impl Model {
    /// Carga el modelo ONNX `bytes`; con `gpu`, en la tarjeta gráfica más
    /// potente (si no hay o no lo admite, en la CPU).
    pub fn load(bytes: &[u8], gpu: bool) -> Result<Self, String> {
        let model = load_model(bytes).map_err(|e| format!("Windows ML no puede cargar el modelo: {e}"))?;
        let (input, input_shape) = only_tensor(&model.InputFeatures().map_err(|e| e.to_string())?, "entrada")?;
        let (output, _) = only_tensor(&model.OutputFeatures().map_err(|e| e.to_string())?, "salida")?;
        let session = |kind| {
            let device = LearningModelDevice::Create(kind)?;
            LearningModelSession::CreateFromModelOnDevice(&model, &device)
        };
        let (session, on_gpu) = match gpu.then(|| session(LearningModelDeviceKind::DirectXHighPerformance)) {
            Some(Ok(session)) => (session, true),
            Some(Err(e)) => {
                log::info!("Windows ML no puede usar la GPU ({e}): se usa la CPU");
                (session(LearningModelDeviceKind::Cpu).map_err(|e| e.to_string())?, false)
            }
            None => (session(LearningModelDeviceKind::Cpu).map_err(|e| e.to_string())?, false),
        };
        Ok(Self { session, input, output, input_shape, on_gpu })
    }

    /// Forma de la entrada (`-1` donde el modelo admite cualquier tamaño).
    pub fn input_shape(&self) -> &[i64] {
        &self.input_shape
    }

    pub fn on_gpu(&self) -> bool {
        self.on_gpu
    }

    /// Ejecuta el modelo con `input` (de forma `shape`) y deja el resultado en `output`.
    pub fn run(&self, shape: &[i64], input: &[f32], output: &mut Vec<f32>) -> Result<(), String> {
        self.evaluate(shape, input, output).map_err(|e| format!("Windows ML: {e}"))
    }

    fn evaluate(&self, shape: &[i64], input: &[f32], output: &mut Vec<f32>) -> windows::core::Result<()> {
        let binding = LearningModelBinding::CreateFromSession(&self.session)?;
        binding.Bind(&self.input, &TensorFloat::CreateFromShapeArrayAndDataArray(shape, input)?)?;
        let result = self.session.Evaluate(&binding, &HSTRING::new())?;
        let tensor: TensorFloat = result.Outputs()?.Lookup(&self.output)?.cast()?;
        // Sin copiar elemento a elemento: los datos se leen del búfer del tensor.
        let reference = tensor.cast::<IMemoryBuffer>()?.CreateReference()?;
        let access = reference.cast::<IMemoryBufferByteAccess>()?;
        let (mut data, mut len) = (std::ptr::null_mut::<u8>(), 0u32);
        // SAFETY: el búfer es válido mientras viva `reference`, y se lee sólo
        // dentro de `len` bytes; puede no estar alineado a 4, así que se copia por bytes.
        unsafe {
            access.GetBuffer(&mut data, &mut len)?;
            output.clear();
            if !data.is_null() {
                output.resize(len as usize / 4, 0.0);
                std::ptr::copy_nonoverlapping(data, output.as_mut_ptr().cast::<u8>(), output.len() * 4);
            }
        }
        reference.Close()?;
        Ok(())
    }
}

fn load_model(bytes: &[u8]) -> windows::core::Result<LearningModel> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.cast::<IAsyncOperation<u32>>()?.join()?;
    writer.FlushAsync()?.join()?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    LearningModel::LoadFromStream(&RandomAccessStreamReference::CreateFromStream(&stream)?)
}

/// Nombre y forma del único tensor de `features`.
fn only_tensor(features: &IVectorView<ILearningModelFeatureDescriptor>, what: &str) -> Result<(HSTRING, Vec<i64>), String> {
    if features.Size().unwrap_or(0) != 1 {
        return Err(format!("el modelo debe tener una sola {what}"));
    }
    let feature = features.GetAt(0).map_err(|e| e.to_string())?;
    if feature.Kind().ok() != Some(LearningModelFeatureKind::Tensor) {
        return Err(format!("la {what} del modelo no es un tensor"));
    }
    let tensor: TensorFeatureDescriptor = feature.cast().map_err(|e| e.to_string())?;
    let shape = tensor.Shape().map_err(|e| e.to_string())?;
    let shape = (0..shape.Size().unwrap_or(0)).filter_map(|i| shape.GetAt(i).ok()).collect();
    Ok((feature.Name().map_err(|e| e.to_string())?, shape))
}
